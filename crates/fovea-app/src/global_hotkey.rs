//! System-wide hotkey that summons Inbox quick entry from anywhere on the desktop (`F-03`).
//!
//! The pieces, from the keyboard to the capture field:
//!
//! 1. [`HotkeyCombo`] names a key combination such as `Ctrl+Alt+Space`, parses and formats it
//!    for tooltips, the README and error messages, and maps it to Win32 `MOD_*` flags and a
//!    virtual-key code. [`DEFAULT_QUICK_ENTRY_HOTKEY`] explains the default.
//! 2. [`GlobalHotkeyGuard`] owns a dedicated listener thread on Windows. The thread registers the
//!    combination with `RegisterHotKey` (`MOD_NOREPEAT`, so holding the keys fires once) and runs
//!    a message loop. On `WM_HOTKEY` it records a request in the shared [`QuickEntrySignal`],
//!    restores and foregrounds the main window (the thread that receives `WM_HOTKEY` is allowed
//!    to take the foreground; a background UI thread is not), and wakes the resting CPUI window.
//!    Dropping the guard unregisters the hotkey and joins the thread.
//! 3. `FoveaApp::ui` consumes the request once per press and runs the same command as the
//!    in-window `Ctrl+Shift+N`: pending drafts are saved first, then Inbox quick entry opens with
//!    the caret in the capture field. Fovea uses its main window in quick-entry mode rather than a
//!    separate capture window.
//!
//! The decisions (parsing, validation, which window to show and how, which messages matter) are
//! plain functions so they can be tested without a real window or a real system-wide hotkey; the
//! Win32 glue only forwards to them. Other platforms compile the same API with no backend.

use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use cpui::Waker;
use thiserror::Error;

/// `MOD_NOREPEAT`: holding the combination down sends a single `WM_HOTKEY` instead of one per
/// keyboard auto-repeat, so a long press cannot queue a burst of summon requests.
const MOD_NOREPEAT: u32 = 0x4000;

/// Default combination for summoning quick entry: `Ctrl+Alt+Space`.
///
/// - It is the chord OmniFocus uses for Quick Entry (`⌃⌥Space`), so the muscle memory of the
///   workflow Fovea follows carries over.
/// - It avoids the combinations Windows and Chinese input methods already own: `Win+…` belongs to
///   the shell, `Alt+Space` opens every window's system menu (and PowerToys Run), and
///   `Ctrl+Space`, `Shift+Space`, `Win+Space` and `Ctrl+Shift` switch or toggle IMEs.
/// - It stays clear of the `Ctrl+Alt+<letter>` chords that QQ, WeChat and TIM register globally
///   (`Ctrl+Alt+A` screenshots, `Ctrl+Alt+Z` / `Ctrl+Alt+W` show their windows).
///
/// Known trade-off: keyboard layouts with an AltGr key report it as `Ctrl+Alt`, so `AltGr+Space`
/// is captured as well; few layouts put anything on that chord.
pub const DEFAULT_QUICK_ENTRY_HOTKEY: HotkeyCombo = HotkeyCombo {
    modifiers: HotkeyModifiers::CTRL.union(HotkeyModifiers::ALT),
    key: HotkeyKey::SPACE,
};

// ---------------------------------------------------------------------------------------------
// Key combination value type
// ---------------------------------------------------------------------------------------------

/// Set of modifier keys in a [`HotkeyCombo`].
///
/// The bits are the Win32 `MOD_ALT`, `MOD_CONTROL`, `MOD_SHIFT` and `MOD_WIN` flags, so mapping to
/// `RegisterHotKey` is a cast.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct HotkeyModifiers(u8);

impl HotkeyModifiers {
    /// No modifier.
    pub const NONE: Self = Self(0);
    /// `Alt` (`MOD_ALT`).
    pub const ALT: Self = Self(0x01);
    /// `Ctrl` (`MOD_CONTROL`).
    pub const CTRL: Self = Self(0x02);
    /// `Shift` (`MOD_SHIFT`).
    pub const SHIFT: Self = Self(0x04);
    /// The Windows logo key (`MOD_WIN`).
    pub const WIN: Self = Self(0x08);

    /// Display order, following the Windows convention `Win+Ctrl+Alt+Shift+Key`.
    const NAMES: [(Self, &'static str); 4] = [
        (Self::WIN, "Win"),
        (Self::CTRL, "Ctrl"),
        (Self::ALT, "Alt"),
        (Self::SHIFT, "Shift"),
    ];

    /// Accepted spellings of each modifier when parsing, compared case-insensitively.
    const ALIASES: [(&'static str, Self); 7] = [
        ("Ctrl", Self::CTRL),
        ("Control", Self::CTRL),
        ("Alt", Self::ALT),
        ("Shift", Self::SHIFT),
        ("Win", Self::WIN),
        ("Windows", Self::WIN),
        ("Super", Self::WIN),
    ];

    /// Both sets of modifiers together.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether every modifier in `other` is also in `self`.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether no modifier is set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The Win32 `MOD_*` flags for `RegisterHotKey`, without `MOD_NOREPEAT`.
    pub const fn win32_flags(self) -> u32 {
        self.0 as u32
    }

    fn from_name(name: &str) -> Option<Self> {
        Self::ALIASES
            .iter()
            .find(|(alias, _)| alias.eq_ignore_ascii_case(name))
            .map(|&(_, modifier)| modifier)
    }

    fn name(self) -> &'static str {
        Self::NAMES
            .iter()
            .find(|&&(modifier, _)| modifier == self)
            .map_or("?", |&(_, name)| name)
    }
}

impl std::ops::BitOr for HotkeyModifiers {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        self.union(rhs)
    }
}

/// Non-modifier keys with a name, as `(canonical name, Win32 virtual-key code)`. The first entry
/// for a code is the one [`HotkeyKey`] displays; later ones are parsing aliases.
const NAMED_KEYS: [(&str, u8); 23] = [
    ("Space", 0x20),
    ("Enter", 0x0D),
    ("Tab", 0x09),
    ("Insert", 0x2D),
    ("Delete", 0x2E),
    ("Home", 0x24),
    ("End", 0x23),
    ("PageUp", 0x21),
    ("PageDown", 0x22),
    ("Up", 0x26),
    ("Down", 0x28),
    ("Left", 0x25),
    ("Right", 0x27),
    ("Spacebar", 0x20),
    ("Return", 0x0D),
    ("Ins", 0x2D),
    ("Del", 0x2E),
    ("PgUp", 0x21),
    ("PgDn", 0x22),
    ("ArrowUp", 0x26),
    ("ArrowDown", 0x28),
    ("ArrowLeft", 0x25),
    ("ArrowRight", 0x27),
];

/// The non-modifier key of a [`HotkeyCombo`]: a letter, a digit, a function key `F1`–`F24`, or
/// one of the named keys (`Space`, `Enter`, `Tab`, `Insert`, `Delete`, `Home`, `End`, `PageUp`,
/// `PageDown` and the arrows).
///
/// Holds the Win32 virtual-key code. Layout-dependent punctuation keys are left out on purpose:
/// their codes differ between keyboard layouts, so a name could not promise a physical key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HotkeyKey(u8);

impl HotkeyKey {
    /// The space bar (`VK_SPACE`).
    pub const SPACE: Self = Self(0x20);

    /// The letter key `letter` (either case), or `None` for anything but ASCII `A`–`Z`.
    pub const fn letter(letter: char) -> Option<Self> {
        if letter.is_ascii_alphabetic() {
            Some(Self(letter.to_ascii_uppercase() as u8))
        } else {
            None
        }
    }

    /// The top-row digit key `digit` (`0`–`9`), or `None` above 9.
    pub const fn digit(digit: u8) -> Option<Self> {
        if digit <= 9 {
            Some(Self(b'0' + digit))
        } else {
            None
        }
    }

    /// The function key `F<number>` (`F1`–`F24`), or `None` outside that range.
    pub const fn function(number: u8) -> Option<Self> {
        if number >= 1 && number <= 24 {
            Some(Self(0x6F + number))
        } else {
            None
        }
    }

    /// Parses a key name such as `Space`, `n`, `7` or `F13`, ignoring ASCII case.
    pub fn from_name(name: &str) -> Option<Self> {
        let name = name.trim();
        let mut chars = name.chars();
        if let (Some(only), None) = (chars.next(), chars.next()) {
            return match only.to_digit(10) {
                Some(digit) => Self::digit(digit as u8),
                None => Self::letter(only),
            };
        }
        if let Some(number) = name.strip_prefix(['F', 'f'])
            && number.bytes().all(|byte| byte.is_ascii_digit())
        {
            return number.parse().ok().and_then(Self::function);
        }
        NAMED_KEYS
            .iter()
            .find(|(alias, _)| alias.eq_ignore_ascii_case(name))
            .map(|&(_, code)| Self(code))
    }

    /// The Win32 virtual-key code for `RegisterHotKey`.
    pub const fn virtual_key(self) -> u32 {
        self.0 as u32
    }

    /// Whether this is one of the function keys `F1`–`F24`.
    pub const fn is_function_key(self) -> bool {
        self.0 >= 0x70 && self.0 <= 0x87
    }
}

impl fmt::Display for HotkeyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            code @ (b'0'..=b'9' | b'A'..=b'Z') => write!(f, "{}", char::from(code)),
            code if self.is_function_key() => write!(f, "F{}", code - 0x6F),
            code => match NAMED_KEYS.iter().find(|&&(_, named)| named == code) {
                Some((name, _)) => f.write_str(name),
                None => write!(f, "VK_{code:02X}"),
            },
        }
    }
}

/// Why a key combination cannot be used as a global hotkey. Messages are user-facing.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum HotkeyComboError {
    /// Nothing was given.
    #[error("快捷键不能为空")]
    Empty,
    /// A `+` without a key on one side, such as `Ctrl++` or `Alt+`.
    #[error("快捷键中有多余的“+”")]
    EmptyPart,
    /// A part is neither a modifier nor a supported key.
    #[error("无法识别的按键“{0}”")]
    UnknownKey(String),
    /// The same modifier appears twice.
    #[error("修饰键“{0}”重复出现")]
    DuplicateModifier(String),
    /// Only modifiers were given.
    #[error("缺少主键，例如 Ctrl+Alt+Space 中的 Space")]
    MissingKey,
    /// More than one non-modifier key was given.
    #[error("快捷键只能包含一个主键")]
    MultipleKeys,
    /// A letter, digit or named key without `Ctrl`, `Alt` or `Win` would swallow ordinary typing
    /// in every program.
    #[error("全局快捷键需要包含 Ctrl、Alt 或 Win（F1–F24 功能键除外），以免拦截正常输入")]
    MissingModifier,
}

/// A global hotkey: modifier keys plus one key, such as `Ctrl+Alt+Space`.
///
/// Parse one with [`str::parse`] and format it with [`fmt::Display`]; both use the
/// `Win+Ctrl+Alt+Shift+Key` spelling, so `combo.to_string().parse()` returns `combo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HotkeyCombo {
    modifiers: HotkeyModifiers,
    key: HotkeyKey,
}

impl HotkeyCombo {
    /// Combines `modifiers` and `key`, refusing combinations that would intercept ordinary
    /// typing ([`HotkeyComboError::MissingModifier`]).
    pub fn new(modifiers: HotkeyModifiers, key: HotkeyKey) -> Result<Self, HotkeyComboError> {
        let has_chord_modifier = modifiers.contains(HotkeyModifiers::CTRL)
            || modifiers.contains(HotkeyModifiers::ALT)
            || modifiers.contains(HotkeyModifiers::WIN);
        if !has_chord_modifier && !key.is_function_key() {
            return Err(HotkeyComboError::MissingModifier);
        }
        Ok(Self { modifiers, key })
    }

    /// The modifier keys.
    pub const fn modifiers(self) -> HotkeyModifiers {
        self.modifiers
    }

    /// The non-modifier key.
    pub const fn key(self) -> HotkeyKey {
        self.key
    }

    /// The `fsModifiers` argument for `RegisterHotKey`, including `MOD_NOREPEAT`.
    pub const fn win32_modifiers(self) -> u32 {
        self.modifiers.win32_flags() | MOD_NOREPEAT
    }

    /// The `vk` argument for `RegisterHotKey`.
    pub const fn virtual_key(self) -> u32 {
        self.key.virtual_key()
    }
}

impl fmt::Display for HotkeyCombo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (modifier, name) in HotkeyModifiers::NAMES {
            if self.modifiers.contains(modifier) {
                write!(f, "{name}+")?;
            }
        }
        write!(f, "{}", self.key)
    }
}

impl FromStr for HotkeyCombo {
    type Err = HotkeyComboError;

    /// Parses `Ctrl+Alt+Space`-style text: parts separated by `+`, surrounding spaces and ASCII
    /// case ignored, modifiers in any order, exactly one key.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        if text.is_empty() {
            return Err(HotkeyComboError::Empty);
        }
        let mut modifiers = HotkeyModifiers::NONE;
        let mut key = None;
        for part in text.split('+').map(str::trim) {
            if part.is_empty() {
                return Err(HotkeyComboError::EmptyPart);
            }
            if let Some(modifier) = HotkeyModifiers::from_name(part) {
                if modifiers.contains(modifier) {
                    return Err(HotkeyComboError::DuplicateModifier(
                        modifier.name().to_string(),
                    ));
                }
                modifiers = modifiers | modifier;
                continue;
            }
            let parsed = HotkeyKey::from_name(part)
                .ok_or_else(|| HotkeyComboError::UnknownKey(part.to_string()))?;
            if key.replace(parsed).is_some() {
                return Err(HotkeyComboError::MultipleKeys);
            }
        }
        let key = key.ok_or(HotkeyComboError::MissingKey)?;
        Self::new(modifiers, key)
    }
}

// ---------------------------------------------------------------------------------------------
// Registration outcome
// ---------------------------------------------------------------------------------------------

/// Win32 `ERROR_HOTKEY_ALREADY_REGISTERED`: another program (or another Fovea) owns the chord.
const ERROR_HOTKEY_ALREADY_REGISTERED: u32 = 1409;

/// Why the global hotkey is not active. Messages are user-facing and name the combination, since
/// they are shown in the app's error banner.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum HotkeyRegisterError {
    /// Another program already registered the same combination.
    #[error(
        "全局快捷键 {0} 已被其他程序占用，暂时无法从任意位置唤出快速入口；窗口内仍可按 Ctrl+Shift+N 快速收集"
    )]
    AlreadyRegistered(HotkeyCombo),
    /// Windows refused the registration for another reason.
    #[error("全局快捷键 {combo} 注册失败（系统错误 {code}）；窗口内仍可按 Ctrl+Shift+N 快速收集")]
    System {
        /// The combination that was refused.
        combo: HotkeyCombo,
        /// The Win32 error code from `GetLastError`.
        code: u32,
    },
    /// The listener thread could not be started.
    #[error("全局快捷键 {0} 未能启用：无法启动后台监听线程；窗口内仍可按 Ctrl+Shift+N 快速收集")]
    ListenerUnavailable(HotkeyCombo),
    /// This platform has no global-hotkey backend yet.
    #[error("当前平台暂不支持全局快捷键 {0}")]
    Unsupported(HotkeyCombo),
}

impl HotkeyRegisterError {
    /// The combination the error is about.
    pub const fn combo(&self) -> HotkeyCombo {
        match self {
            Self::AlreadyRegistered(combo)
            | Self::System { combo, .. }
            | Self::ListenerUnavailable(combo)
            | Self::Unsupported(combo) => *combo,
        }
    }

    /// Classifies the `GetLastError` code of a failed `RegisterHotKey`.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    fn from_win32(combo: HotkeyCombo, code: u32) -> Self {
        if code == ERROR_HOTKEY_ALREADY_REGISTERED {
            Self::AlreadyRegistered(combo)
        } else {
            Self::System { combo, code }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Hand-off between the listener thread and the UI thread
// ---------------------------------------------------------------------------------------------

/// Shared, cloneable hand-off through which other threads ask the UI to open quick entry.
///
/// The hotkey listener thread calls [`request`](Self::request) and then [`wake`](Self::wake);
/// `FoveaApp::ui` takes the request on the UI thread. Requests do not accumulate: pressing the
/// hotkey twice before the UI gets to it opens quick entry once.
#[derive(Debug, Clone, Default)]
pub struct QuickEntrySignal {
    shared: Arc<SignalShared>,
}

#[derive(Debug, Default)]
struct SignalShared {
    pending: AtomicBool,
    /// Published by the UI thread on its first frame; `None` before that.
    waker: Mutex<Option<Waker>>,
}

impl QuickEntrySignal {
    /// A signal with no pending request and no waker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records that quick entry should open. Idempotent until the UI takes it.
    pub fn request(&self) {
        self.shared.pending.store(true, Ordering::Release);
    }

    /// Whether a request is waiting for the UI.
    pub fn is_pending(&self) -> bool {
        self.shared.pending.load(Ordering::Acquire)
    }

    /// Asks the resting UI to draw a frame so it sees the request. Returns `false` when the UI has
    /// not published a waker yet (before its first frame), so the caller can fall back.
    pub fn wake(&self) -> bool {
        // Clone out of the lock: `Waker::wake` posts to the event loop and must not run under it.
        let waker = self.lock_waker().clone();
        match waker {
            Some(waker) => {
                waker.wake();
                true
            }
            None => false,
        }
    }

    /// Takes the pending request, if any; only one caller sees each request.
    pub(crate) fn take_request(&self) -> bool {
        self.shared.pending.swap(false, Ordering::AcqRel)
    }

    /// Stores the UI's waker the first time; later calls cost one uncontended lock.
    pub(crate) fn publish_waker(&self, make_waker: impl FnOnce() -> Waker) {
        let mut waker = self.lock_waker();
        if waker.is_none() {
            *waker = Some(make_waker());
        }
    }

    /// Whether the UI has published its waker.
    #[cfg(test)]
    pub(crate) fn has_waker(&self) -> bool {
        self.lock_waker().is_some()
    }

    fn lock_waker(&self) -> MutexGuard<'_, Option<Waker>> {
        self.shared
            .waker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

// ---------------------------------------------------------------------------------------------
// Window restore decisions
// ---------------------------------------------------------------------------------------------

/// Class name winit gives every window it creates.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const WINIT_WINDOW_CLASS: &str = "Window Class";

/// Title of Fovea's main window (`crate::window_options`).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const MAIN_WINDOW_TITLE: &str = "Fovea";

/// How to bring the main window back before foregrounding it.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShowCommand {
    /// `SW_RESTORE`: un-minimizes to the size it had before, maximized included.
    Restore,
    /// `SW_SHOW`: shows a window hidden with `SW_HIDE` (closed to the tray) at its current size.
    Show,
}

/// Chooses how to make the main window visible: restore a minimized one (even if it was hidden
/// afterwards), show a hidden one, and leave a visible one alone, since `SW_RESTORE` would
/// un-maximize it.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn plan_main_window_show(visible: bool, iconic: bool) -> Option<ShowCommand> {
    if iconic {
        Some(ShowCommand::Restore)
    } else if !visible {
        Some(ShowCommand::Show)
    } else {
        None
    }
}

/// Ranks this process's top-level windows as candidates for the main window; 0 means "never".
///
/// The main window is the winit window titled `Fovea`, which is found even while hidden in the
/// tray. A visible winit window with another title is a fallback for a retitled main window, but
/// a hidden one is never picked: showing some helper window would be worse than doing nothing.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn main_window_score(class_name: &str, title: &str, visible: bool) -> u8 {
    if class_name != WINIT_WINDOW_CLASS {
        return 0;
    }
    match (title.starts_with(MAIN_WINDOW_TITLE), visible) {
        (true, true) => 3,
        (true, false) => 2,
        (false, true) => 1,
        (false, false) => 0,
    }
}

// ---------------------------------------------------------------------------------------------
// Guard
// ---------------------------------------------------------------------------------------------

/// Keeps the global hotkey registered while alive.
///
/// Dropping it asks the listener thread to unregister the hotkey and waits for it to exit (up to a
/// short bound, so a wedged Win32 call can never hang shutdown).
pub struct GlobalHotkeyGuard {
    combo: HotkeyCombo,
    #[cfg(target_os = "windows")]
    _listener: win32::Listener,
}

impl GlobalHotkeyGuard {
    /// Registers `combo` system-wide; each press records a request in `signal`, brings Fovea's
    /// main window to the front, and wakes the UI.
    ///
    /// Fails with [`HotkeyRegisterError::AlreadyRegistered`] when another program owns the
    /// combination, and with [`HotkeyRegisterError::Unsupported`] off Windows.
    pub fn register(
        combo: HotkeyCombo,
        signal: QuickEntrySignal,
    ) -> Result<Self, HotkeyRegisterError> {
        #[cfg(target_os = "windows")]
        {
            Self::start(combo, signal, Box::new(win32::SystemHost))
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = signal;
            Err(HotkeyRegisterError::Unsupported(combo))
        }
    }

    /// Starts the listener with `host` performing the Win32 side effects (fakes in tests).
    #[cfg(target_os = "windows")]
    fn start(
        combo: HotkeyCombo,
        signal: QuickEntrySignal,
        host: Box<dyn win32::HotkeyHost>,
    ) -> Result<Self, HotkeyRegisterError> {
        let listener = win32::Listener::spawn(combo, signal, host)?;
        Ok(Self {
            combo,
            _listener: listener,
        })
    }

    /// The registered combination.
    pub const fn combo(&self) -> HotkeyCombo {
        self.combo
    }
}

impl fmt::Debug for GlobalHotkeyGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GlobalHotkeyGuard")
            .field("combo", &self.combo)
            .finish_non_exhaustive()
    }
}

type HotkeyRegistrarFn = dyn Fn(HotkeyCombo, QuickEntrySignal) -> Result<GlobalHotkeyGuard, HotkeyRegisterError>
    + Send
    + Sync;

struct ControllerInner {
    signal: QuickEntrySignal,
    active: Option<GlobalHotkeyGuard>,
    registrar: Arc<HotkeyRegistrarFn>,
}

/// Thread-safe handle that owns and dynamically rebinds the active system-wide quick-entry
/// [`GlobalHotkeyGuard`] at runtime (`F-03`).
///
/// Calling [`rebind`](Self::rebind) with `Some(new_combo)` immediately unregisters any previously
/// bound hotkey (dropping the previous guard and joining its Win32 listener thread) before
/// registering `new_combo`. Calling `rebind(None)` unregisters the active hotkey cleanly without
/// keeping a background thread running.
#[derive(Clone)]
pub struct GlobalHotkeyController {
    inner: Arc<Mutex<ControllerInner>>,
}

impl GlobalHotkeyController {
    /// Creates an inactive controller bound to `signal` using the real OS [`GlobalHotkeyGuard::register`]
    /// backend. Call [`rebind`](Self::rebind) to register an initial combination.
    pub fn new(signal: QuickEntrySignal) -> Self {
        Self::with_registrar(signal, GlobalHotkeyGuard::register)
    }

    /// Creates an inactive controller with an injectable registration callback so tests can verify
    /// runtime rebinding, disable, and conflict handling without registering a real OS hotkey.
    pub fn with_registrar(
        signal: QuickEntrySignal,
        registrar: impl Fn(
            HotkeyCombo,
            QuickEntrySignal,
        ) -> Result<GlobalHotkeyGuard, HotkeyRegisterError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ControllerInner {
                signal,
                active: None,
                registrar: Arc::new(registrar),
            })),
        }
    }

    /// Returns the currently registered [`HotkeyCombo`], or `None` when disabled or conflicted.
    pub fn active_combo(&self) -> Option<HotkeyCombo> {
        let guard = self.lock_inner();
        guard.active.as_ref().map(GlobalHotkeyGuard::combo)
    }

    /// Dynamically rebinds the system-wide hotkey to `next` (`Some(combo)` to register, `None` to
    /// unregister and disable).
    ///
    /// - If `next == self.active_combo()`, this is a fast no-op and returns `Ok(next)`.
    /// - Otherwise, the previous guard is dropped first (unregistering the old OS hotkey) and, when
    ///   `next` is `Some(combo)`, the new combination is registered immediately.
    /// - On registration failure, no stale hotkey remains active and the typed
    ///   [`HotkeyRegisterError`] is returned so the UI can surface conflict feedback.
    pub fn rebind(
        &self,
        next: Option<HotkeyCombo>,
    ) -> Result<Option<HotkeyCombo>, HotkeyRegisterError> {
        let mut inner = self.lock_inner();
        if inner.active.as_ref().map(GlobalHotkeyGuard::combo) == next {
            return Ok(next);
        }
        // Explicitly drop the previous guard first so Win32 `UnregisterHotKey` completes on the
        // listener thread before attempting to register the replacement combination.
        inner.active = None;
        let Some(combo) = next else {
            return Ok(None);
        };
        let signal = inner.signal.clone();
        let registrar = Arc::clone(&inner.registrar);
        match registrar(combo, signal) {
            Ok(guard) => {
                inner.active = Some(guard);
                Ok(Some(combo))
            }
            Err(err) => Err(err),
        }
    }

    /// Unregisters any currently active global hotkey and stops its listener thread.
    pub fn unregister(&self) {
        let mut inner = self.lock_inner();
        inner.active = None;
    }

    fn lock_inner(&self) -> MutexGuard<'_, ControllerInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl fmt::Debug for GlobalHotkeyController {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GlobalHotkeyController")
            .field("active_combo", &self.active_combo())
            .finish_non_exhaustive()
    }
}

/// RAII desktop-lifetime guard that unregisters the hotkey held by a [`GlobalHotkeyController`]
/// when dropped (e.g. right after `cpui::run` exits).
#[derive(Debug)]
pub struct GlobalHotkeyControllerGuard {
    controller: GlobalHotkeyController,
}

impl GlobalHotkeyControllerGuard {
    /// Wraps `controller` so dropping this guard immediately unregisters any active hotkey.
    pub fn new(controller: GlobalHotkeyController) -> Self {
        Self { controller }
    }

    /// Borrows the underlying [`GlobalHotkeyController`].
    pub fn controller(&self) -> &GlobalHotkeyController {
        &self.controller
    }
}

impl Drop for GlobalHotkeyControllerGuard {
    fn drop(&mut self) {
        self.controller.unregister();
    }
}

// ---------------------------------------------------------------------------------------------
// Win32 listener thread
// ---------------------------------------------------------------------------------------------

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod win32 {
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use std::sync::mpsc::{self, RecvTimeoutError, Sender};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use super::{
        HotkeyCombo, HotkeyRegisterError, QuickEntrySignal, ShowCommand, main_window_score,
        plan_main_window_show,
    };

    type Hwnd = *mut c_void;
    type Bool = i32;
    type Dword = u32;
    type Wparam = usize;
    type Lparam = isize;
    type WndEnumProc = unsafe extern "system" fn(hwnd: Hwnd, lparam: Lparam) -> Bool;

    const WM_USER: u32 = 0x0400;
    const WM_APP: u32 = 0x8000;
    const WM_HOTKEY: u32 = 0x0312;
    /// Private thread message asking the listener loop to unregister and exit.
    const WM_FOVEA_HOTKEY_STOP: u32 = WM_APP + 0x0F03;
    const PM_NOREMOVE: u32 = 0x0000;
    const SW_SHOW: i32 = 5;
    const SW_RESTORE: i32 = 9;

    /// Identifier of Fovea's hotkey among the listener thread's hotkeys (an application may use
    /// 0x0000–0xBFFF).
    const QUICK_ENTRY_HOTKEY_ID: i32 = 0x0F03;

    /// How long `spawn` waits for the listener to report its registration. `RegisterHotKey`
    /// answers immediately; this only bounds a thread that never got scheduled.
    const READY_TIMEOUT: Duration = Duration::from_secs(5);
    /// How long `Drop` waits for the listener to exit before leaving it detached.
    const STOP_TIMEOUT: Duration = Duration::from_secs(2);
    const STOP_POST_ATTEMPTS: u32 = 20;
    const STOP_POST_RETRY: Duration = Duration::from_millis(10);

    #[derive(Clone, Copy)]
    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[derive(Clone, Copy)]
    #[repr(C)]
    struct Msg {
        hwnd: Hwnd,
        message: u32,
        wparam: Wparam,
        lparam: Lparam,
        time: Dword,
        pt: Point,
    }

    impl Msg {
        const fn zeroed() -> Self {
            Self {
                hwnd: null_mut(),
                message: 0,
                wparam: 0,
                lparam: 0,
                time: 0,
                pt: Point { x: 0, y: 0 },
            }
        }
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadId() -> Dword;
        fn GetCurrentProcessId() -> Dword;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterHotKey(hwnd: Hwnd, id: i32, fs_modifiers: u32, vk: u32) -> Bool;
        fn UnregisterHotKey(hwnd: Hwnd, id: i32) -> Bool;
        fn GetMessageW(
            lp_msg: *mut Msg,
            hwnd: Hwnd,
            msg_filter_min: u32,
            msg_filter_max: u32,
        ) -> Bool;
        fn PeekMessageW(
            lp_msg: *mut Msg,
            hwnd: Hwnd,
            msg_filter_min: u32,
            msg_filter_max: u32,
            remove_msg: u32,
        ) -> Bool;
        fn PostThreadMessageW(id_thread: Dword, msg: u32, wparam: Wparam, lparam: Lparam) -> Bool;
        fn EnumWindows(lp_enum_func: WndEnumProc, lparam: Lparam) -> Bool;
        fn GetWindowThreadProcessId(hwnd: Hwnd, lpdw_process_id: *mut Dword) -> Dword;
        fn GetClassNameW(hwnd: Hwnd, lp_class_name: *mut u16, n_max_count: i32) -> i32;
        fn InternalGetWindowText(hwnd: Hwnd, p_string: *mut u16, cch_max_count: i32) -> i32;
        fn IsWindowVisible(hwnd: Hwnd) -> Bool;
        fn IsIconic(hwnd: Hwnd) -> Bool;
        fn ShowWindowAsync(hwnd: Hwnd, n_cmd_show: i32) -> Bool;
        fn SetForegroundWindow(hwnd: Hwnd) -> Bool;
    }

    /// The Win32 side effects of the listener thread, swappable so tests exercise the real thread
    /// and message loop without ever registering a system-wide hotkey.
    pub(super) trait HotkeyHost: Send + 'static {
        /// Registers the hotkey for the calling (listener) thread; `Err` carries `GetLastError`.
        fn register(&mut self, modifiers: u32, virtual_key: u32) -> Result<(), u32>;
        /// Undoes [`register`](Self::register); called on the same thread.
        fn unregister(&mut self);
        /// Shows and foregrounds Fovea's main window.
        fn summon_main_window(&mut self);
        /// Wakes the UI when it has not published a CPUI waker yet.
        fn wake_without_waker(&mut self);
    }

    /// The real Win32 host.
    pub(super) struct SystemHost;

    impl HotkeyHost for SystemHost {
        fn register(&mut self, modifiers: u32, virtual_key: u32) -> Result<(), u32> {
            // SAFETY: A null HWND ties the hotkey to the calling thread's message queue; the call
            // takes no pointers.
            let registered = unsafe {
                RegisterHotKey(null_mut(), QUICK_ENTRY_HOTKEY_ID, modifiers, virtual_key)
            } != 0;
            if registered {
                Ok(())
            } else {
                let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                Err(u32::try_from(code).unwrap_or(0))
            }
        }

        fn unregister(&mut self) {
            // SAFETY: Unregisters the id this thread registered with a null HWND; the call takes
            // no pointers and fails harmlessly if nothing is registered.
            unsafe {
                let _ = UnregisterHotKey(null_mut(), QUICK_ENTRY_HOTKEY_ID);
            }
        }

        fn summon_main_window(&mut self) {
            // The tray owns showing the main window (it also knows about hide-to-tray); this
            // module's own lookup only covers the case where the tray could not find it.
            if !crate::tray::show_main_window() {
                let _ = show_and_foreground_main_window();
            }
        }

        fn wake_without_waker(&mut self) {
            crate::win32_wake_process_windows();
        }
    }

    /// What the listener loop does with one message.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum LoopStep {
        Summon,
        Stop,
        Ignore,
    }

    fn classify_message(message: u32, wparam: Wparam) -> LoopStep {
        match message {
            WM_HOTKEY if wparam == QUICK_ENTRY_HOTKEY_ID as Wparam => LoopStep::Summon,
            WM_FOVEA_HOTKEY_STOP => LoopStep::Stop,
            _ => LoopStep::Ignore,
        }
    }

    /// The running listener thread; dropping it stops the thread.
    pub(super) struct Listener {
        thread_id: Dword,
        worker: Option<JoinHandle<()>>,
        /// Disconnects when the thread ends (its sender is dropped), even by panic.
        exited: mpsc::Receiver<()>,
    }

    impl Listener {
        /// Starts the thread and waits for its registration result, so a combination owned by
        /// another program is reported to the caller instead of failing silently.
        pub(super) fn spawn(
            combo: HotkeyCombo,
            signal: QuickEntrySignal,
            host: Box<dyn HotkeyHost>,
        ) -> Result<Self, HotkeyRegisterError> {
            let (ready_tx, ready_rx) = mpsc::channel::<Result<Dword, u32>>();
            let (exit_tx, exit_rx) = mpsc::channel::<()>();
            let worker = thread::Builder::new()
                .name("fovea-global-hotkey".to_string())
                .spawn(move || {
                    let _exit_tx = exit_tx;
                    run_listener(combo, &signal, host, &ready_tx);
                })
                .map_err(|_| HotkeyRegisterError::ListenerUnavailable(combo))?;

            match ready_rx.recv_timeout(READY_TIMEOUT) {
                Ok(Ok(thread_id)) => Ok(Self {
                    thread_id,
                    worker: Some(worker),
                    exited: exit_rx,
                }),
                Ok(Err(code)) => {
                    // The thread returns right after reporting the failure.
                    let _ = worker.join();
                    Err(HotkeyRegisterError::from_win32(combo, code))
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let _ = worker.join();
                    Err(HotkeyRegisterError::ListenerUnavailable(combo))
                }
                // Dropping `ready_rx` makes a late listener's report fail, after which it
                // unregisters and exits on its own.
                Err(RecvTimeoutError::Timeout) => {
                    Err(HotkeyRegisterError::ListenerUnavailable(combo))
                }
            }
        }

        #[cfg(test)]
        fn post(&self, message: u32, wparam: Wparam) -> bool {
            // SAFETY: Posts a pointer-free message to this listener's thread queue.
            unsafe { PostThreadMessageW(self.thread_id, message, wparam, 0) != 0 }
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let Some(worker) = self.worker.take() else {
                return;
            };
            for _ in 0..STOP_POST_ATTEMPTS {
                // SAFETY: Posts a pointer-free private message to the listener's thread id;
                // fails harmlessly once that thread has exited.
                let posted =
                    unsafe { PostThreadMessageW(self.thread_id, WM_FOVEA_HOTKEY_STOP, 0, 0) } != 0;
                if posted || worker.is_finished() {
                    break;
                }
                thread::sleep(STOP_POST_RETRY);
            }
            match self.exited.recv_timeout(STOP_TIMEOUT) {
                // Still inside a Win32 call: leave it detached rather than hang Fovea's exit.
                Err(RecvTimeoutError::Timeout) => {}
                Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                    let _ = worker.join();
                }
            }
        }
    }

    fn run_listener(
        combo: HotkeyCombo,
        signal: &QuickEntrySignal,
        mut host: Box<dyn HotkeyHost>,
        ready: &Sender<Result<Dword, u32>>,
    ) {
        let mut msg = Msg::zeroed();
        // SAFETY: `msg` is a valid, writable `MSG`. Peeking makes Windows create this thread's
        // message queue before its id is published, so `Drop` can always post the stop request.
        let thread_id = unsafe {
            let _ = PeekMessageW(&mut msg, null_mut(), WM_USER, WM_USER, PM_NOREMOVE);
            GetCurrentThreadId()
        };
        if let Err(code) = host.register(combo.win32_modifiers(), combo.virtual_key()) {
            let _ = ready.send(Err(code));
            return;
        }
        if ready.send(Ok(thread_id)).is_err() {
            host.unregister();
            return;
        }
        loop {
            // SAFETY: `msg` is a valid, writable `MSG`; a null HWND retrieves this thread's
            // messages, including the thread messages `WM_HOTKEY` and the stop request.
            let got = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
            // 0 is `WM_QUIT` and -1 an invalid call; the loop cannot continue either way.
            if got == 0 || got == -1 {
                break;
            }
            match classify_message(msg.message, msg.wparam) {
                LoopStep::Summon => {
                    // Request first, so the frame that the restore itself triggers sees it.
                    signal.request();
                    host.summon_main_window();
                    if !signal.wake() {
                        host.wake_without_waker();
                    }
                }
                LoopStep::Stop => break,
                LoopStep::Ignore => {}
            }
        }
        host.unregister();
    }

    /// Shows Fovea's main window if it is minimized or hidden (`SW_HIDE`, e.g. closed to the tray)
    /// and brings it to the foreground. Returns whether Windows accepted the foreground change.
    ///
    /// Runs on the listener thread right after `WM_HOTKEY`: Windows lets the process that received
    /// the hotkey take the foreground. Only calls that send no message to the UI thread are used
    /// (`InternalGetWindowText`, `ShowWindowAsync`), so a busy or exiting UI thread can never
    /// block the listener.
    ///
    /// The single place that restores the window, so it can be swapped for a shared
    /// "show the main window" routine (for example the tray's).
    pub(super) fn show_and_foreground_main_window() -> bool {
        let Some(hwnd) = find_main_window() else {
            return false;
        };
        // SAFETY: `hwnd` came from `EnumWindows` for this process; all of these accept any HWND
        // and fail harmlessly if the window was destroyed in the meantime.
        unsafe {
            let visible = IsWindowVisible(hwnd) != 0;
            let iconic = IsIconic(hwnd) != 0;
            match plan_main_window_show(visible, iconic) {
                Some(ShowCommand::Restore) => {
                    let _ = ShowWindowAsync(hwnd, SW_RESTORE);
                }
                Some(ShowCommand::Show) => {
                    let _ = ShowWindowAsync(hwnd, SW_SHOW);
                }
                None => {}
            }
            SetForegroundWindow(hwnd) != 0
        }
    }

    /// Finds this process's main window among all top-level windows, hidden ones included.
    fn find_main_window() -> Option<Hwnd> {
        struct Search {
            process_id: Dword,
            best: Hwnd,
            best_score: u8,
        }

        unsafe extern "system" fn visit(hwnd: Hwnd, lparam: Lparam) -> Bool {
            // SAFETY: `lparam` is the `Search` that `find_main_window` lends to the synchronous
            // `EnumWindows` call below, and nothing else references it meanwhile.
            let search = unsafe { &mut *(lparam as *mut Search) };
            let mut process_id: Dword = 0;
            let mut class_buf = [0u16; 64];
            let mut title_buf = [0u16; 64];
            // SAFETY: `hwnd` comes from `EnumWindows`; every out-pointer is a live stack buffer
            // whose capacity is passed with it. None of these calls sends a message to `hwnd`.
            let (class_len, title_len, visible) = unsafe {
                GetWindowThreadProcessId(hwnd, &mut process_id);
                if process_id != search.process_id {
                    return 1;
                }
                (
                    GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32),
                    InternalGetWindowText(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32),
                    IsWindowVisible(hwnd) != 0,
                )
            };
            let class_name = utf16_prefix(&class_buf, class_len);
            let title = utf16_prefix(&title_buf, title_len);
            let score = main_window_score(&class_name, &title, visible);
            if score > search.best_score {
                search.best_score = score;
                search.best = hwnd;
            }
            1
        }

        let mut search = Search {
            // SAFETY: `GetCurrentProcessId` has no preconditions.
            process_id: unsafe { GetCurrentProcessId() },
            best: null_mut(),
            best_score: 0,
        };
        // SAFETY: `visit` only dereferences `lparam` as the `Search` above, which outlives the
        // synchronous enumeration.
        unsafe {
            let _ = EnumWindows(visit, (&raw mut search) as Lparam);
        }
        (!search.best.is_null()).then_some(search.best)
    }

    fn utf16_prefix(buffer: &[u16], len: i32) -> String {
        let len = usize::try_from(len).unwrap_or(0).min(buffer.len());
        String::from_utf16_lossy(&buffer[..len])
    }

    #[cfg(test)]
    mod tests {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        use cpui::Waker;

        use super::super::{
            DEFAULT_QUICK_ENTRY_HOTKEY, GlobalHotkeyGuard, HotkeyCombo, HotkeyRegisterError,
            QuickEntrySignal,
        };
        use super::{
            HotkeyHost, LoopStep, QUICK_ENTRY_HOTKEY_ID, WM_FOVEA_HOTKEY_STOP, WM_HOTKEY, WM_USER,
            classify_message,
        };

        #[derive(Default)]
        struct HostLog {
            registered: Vec<(u32, u32)>,
            unregistered: usize,
            summoned: usize,
            fallback_wakes: usize,
        }

        /// Records every side effect instead of calling Win32, so no system-wide hotkey exists.
        struct FakeHost {
            log: Arc<Mutex<HostLog>>,
            fail_with: Option<u32>,
        }

        impl HotkeyHost for FakeHost {
            fn register(&mut self, modifiers: u32, virtual_key: u32) -> Result<(), u32> {
                self.log
                    .lock()
                    .unwrap()
                    .registered
                    .push((modifiers, virtual_key));
                self.fail_with.map_or(Ok(()), Err)
            }

            fn unregister(&mut self) {
                self.log.lock().unwrap().unregistered += 1;
            }

            fn summon_main_window(&mut self) {
                self.log.lock().unwrap().summoned += 1;
            }

            fn wake_without_waker(&mut self) {
                self.log.lock().unwrap().fallback_wakes += 1;
            }
        }

        fn fake_host(fail_with: Option<u32>) -> (Box<FakeHost>, Arc<Mutex<HostLog>>) {
            let log = Arc::new(Mutex::new(HostLog::default()));
            let host = FakeHost {
                log: Arc::clone(&log),
                fail_with,
            };
            (Box::new(host), log)
        }

        fn wait_until(mut done: impl FnMut() -> bool) -> bool {
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(5) {
                if done() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            done()
        }

        #[test]
        fn listener_messages_are_classified_by_hotkey_id() {
            assert_eq!(
                classify_message(WM_HOTKEY, QUICK_ENTRY_HOTKEY_ID as usize),
                LoopStep::Summon
            );
            assert_eq!(classify_message(WM_HOTKEY, 0x0001), LoopStep::Ignore);
            assert_eq!(classify_message(WM_FOVEA_HOTKEY_STOP, 0), LoopStep::Stop);
            assert_eq!(classify_message(WM_USER, 0), LoopStep::Ignore);
        }

        #[test]
        fn listener_thread_records_summons_wakes_and_unregisters_on_drop() {
            let signal = QuickEntrySignal::new();
            let (host, log) = fake_host(None);
            let guard = GlobalHotkeyGuard::start(DEFAULT_QUICK_ENTRY_HOTKEY, signal.clone(), host)
                .expect("fake registration succeeds");
            assert_eq!(guard.combo(), DEFAULT_QUICK_ENTRY_HOTKEY);
            assert_eq!(
                log.lock().unwrap().registered,
                vec![(0x4003, 0x20)],
                "Ctrl+Alt+Space with MOD_NOREPEAT is registered exactly once"
            );

            // A hotkey with another id is ignored; messages are handled in order, so once the
            // real one has been handled the foreign one was already skipped.
            assert!(guard._listener.post(WM_HOTKEY, 0x0001));
            assert!(
                guard
                    ._listener
                    .post(WM_HOTKEY, QUICK_ENTRY_HOTKEY_ID as usize)
            );
            assert!(wait_until(|| log.lock().unwrap().fallback_wakes == 1));
            assert!(signal.take_request(), "the press must be recorded");
            {
                let log = log.lock().unwrap();
                assert_eq!(log.summoned, 1);
                assert_eq!(
                    log.fallback_wakes, 1,
                    "without a published waker the fallback wake runs"
                );
            }

            // Once the UI has published its waker, the waker is used instead of the fallback.
            let wakes = Arc::new(AtomicUsize::new(0));
            let wakes_seen = Arc::clone(&wakes);
            signal.publish_waker(|| {
                Waker::new(move || {
                    wakes_seen.fetch_add(1, Ordering::SeqCst);
                })
            });
            assert!(
                guard
                    ._listener
                    .post(WM_HOTKEY, QUICK_ENTRY_HOTKEY_ID as usize)
            );
            assert!(wait_until(|| wakes.load(Ordering::SeqCst) == 1));
            assert!(signal.is_pending());
            {
                let log = log.lock().unwrap();
                assert_eq!(log.summoned, 2);
                assert_eq!(log.fallback_wakes, 1);
                assert_eq!(
                    log.unregistered, 0,
                    "still registered while the guard lives"
                );
            }

            // Dropping the guard stops the loop, unregisters on the listener thread, and joins.
            drop(guard);
            let log = log.lock().unwrap();
            assert_eq!(log.unregistered, 1);
            assert_eq!(log.registered.len(), 1);
        }

        #[test]
        fn listener_reports_a_combination_owned_by_another_program() {
            let combo: HotkeyCombo = "Ctrl+Alt+Space".parse().unwrap();

            let (host, log) = fake_host(Some(1409));
            let err = GlobalHotkeyGuard::start(combo, QuickEntrySignal::new(), host)
                .expect_err("ERROR_HOTKEY_ALREADY_REGISTERED must be reported");
            assert_eq!(err, HotkeyRegisterError::AlreadyRegistered(combo));
            let message = err.to_string();
            assert!(message.contains("Ctrl+Alt+Space"), "{message}");
            assert!(message.contains("占用"), "{message}");
            assert_eq!(
                log.lock().unwrap().unregistered,
                0,
                "nothing to unregister after a refused registration"
            );

            let (host, _) = fake_host(Some(5));
            let err = GlobalHotkeyGuard::start(combo, QuickEntrySignal::new(), host)
                .expect_err("other Win32 errors are reported too");
            assert_eq!(err, HotkeyRegisterError::System { combo, code: 5 });
            assert!(err.to_string().contains("系统错误 5"));
        }

        #[test]
        fn controller_dynamically_rebinds_handles_conflicts_and_unregisters_on_guard_drop() {
            use super::super::{GlobalHotkeyController, GlobalHotkeyControllerGuard};

            let log = Arc::new(Mutex::new(HostLog::default()));
            let conflict_combo: HotkeyCombo = "Ctrl+Alt+Q".parse().unwrap();
            let log_for_cb = Arc::clone(&log);
            let controller = GlobalHotkeyController::with_registrar(
                QuickEntrySignal::new(),
                move |combo, signal| {
                    let fail_with = (combo == conflict_combo).then_some(1409);
                    let host = Box::new(FakeHost {
                        log: Arc::clone(&log_for_cb),
                        fail_with,
                    });
                    GlobalHotkeyGuard::start(combo, signal, host)
                },
            );
            let guard = GlobalHotkeyControllerGuard::new(controller.clone());

            let initial: HotkeyCombo = "Ctrl+Alt+Space".parse().unwrap();
            assert_eq!(controller.rebind(Some(initial)), Ok(Some(initial)));
            assert_eq!(controller.active_combo(), Some(initial));

            // Rebinding to the same combo is a no-op (no duplicate register/unregister).
            assert_eq!(controller.rebind(Some(initial)), Ok(Some(initial)));
            assert_eq!(log.lock().unwrap().registered.len(), 1);
            assert_eq!(log.lock().unwrap().unregistered, 0);

            // Rebinding to a new combo unregisters the previous combo first, then registers new.
            let next: HotkeyCombo = "Ctrl+Shift+Space".parse().unwrap();
            assert_eq!(controller.rebind(Some(next)), Ok(Some(next)));
            assert_eq!(controller.active_combo(), Some(next));
            {
                let log = log.lock().unwrap();
                assert_eq!(log.unregistered, 1);
                assert_eq!(log.registered.len(), 2);
                assert_eq!(
                    log.registered[1],
                    (next.win32_modifiers(), next.virtual_key())
                );
            }

            // Rebinding to a conflicted combo unregisters the previous one and reports error.
            assert_eq!(
                controller.rebind(Some(conflict_combo)),
                Err(HotkeyRegisterError::AlreadyRegistered(conflict_combo))
            );
            assert_eq!(controller.active_combo(), None);
            assert_eq!(log.lock().unwrap().unregistered, 2);

            // Rebinding back to a free combo succeeds again, and disabling unregisters it.
            assert_eq!(controller.rebind(Some(initial)), Ok(Some(initial)));
            assert_eq!(controller.rebind(None), Ok(None));
            assert_eq!(controller.active_combo(), None);
            assert_eq!(log.lock().unwrap().unregistered, 3);

            // Guard drop unregisters an active hotkey immediately.
            assert_eq!(controller.rebind(Some(next)), Ok(Some(next)));
            drop(guard);
            assert_eq!(controller.active_combo(), None);
            assert_eq!(log.lock().unwrap().unregistered, 4);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use cpui::Waker;

    use super::{
        DEFAULT_QUICK_ENTRY_HOTKEY, HotkeyCombo, HotkeyComboError, HotkeyKey, HotkeyModifiers,
        HotkeyRegisterError, QuickEntrySignal, ShowCommand, main_window_score,
        plan_main_window_show,
    };

    fn parse(text: &str) -> Result<HotkeyCombo, HotkeyComboError> {
        text.parse()
    }

    #[test]
    fn default_combo_is_ctrl_alt_space_with_norepeat() {
        assert_eq!(DEFAULT_QUICK_ENTRY_HOTKEY.to_string(), "Ctrl+Alt+Space");
        assert_eq!(parse("Ctrl+Alt+Space"), Ok(DEFAULT_QUICK_ENTRY_HOTKEY));
        // The constant bypasses `new`, so prove it would pass validation too.
        assert_eq!(
            HotkeyCombo::new(
                DEFAULT_QUICK_ENTRY_HOTKEY.modifiers(),
                DEFAULT_QUICK_ENTRY_HOTKEY.key()
            ),
            Ok(DEFAULT_QUICK_ENTRY_HOTKEY)
        );
        // MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, VK_SPACE.
        assert_eq!(DEFAULT_QUICK_ENTRY_HOTKEY.win32_modifiers(), 0x4003);
        assert_eq!(DEFAULT_QUICK_ENTRY_HOTKEY.virtual_key(), 0x20);
    }

    #[test]
    fn parsing_is_lenient_and_formatting_is_canonical() {
        for (input, canonical) in [
            ("ctrl + alt + space", "Ctrl+Alt+Space"),
            ("Alt+Control+SPACEBAR", "Ctrl+Alt+Space"),
            ("shift+win+f12", "Win+Shift+F12"),
            ("Super+Q", "Win+Q"),
            ("Ctrl+Shift+7", "Ctrl+Shift+7"),
            ("alt+pgdn", "Alt+PageDown"),
            ("Ctrl+Alt+Return", "Ctrl+Alt+Enter"),
            (
                "Windows+Ctrl+Alt+Shift+ArrowLeft",
                "Win+Ctrl+Alt+Shift+Left",
            ),
            ("F13", "F13"),
            ("Shift+F5", "Shift+F5"),
        ] {
            let combo = parse(input).unwrap_or_else(|err| panic!("{input}: {err}"));
            assert_eq!(combo.to_string(), canonical, "{input}");
            assert_eq!(parse(canonical), Ok(combo), "round trip of {canonical}");
        }
    }

    #[test]
    fn combos_map_to_win32_modifier_flags_and_virtual_keys() {
        let cases = [
            ("Win+Shift+F12", 0x0008 | 0x0004 | 0x4000, 0x7B),
            ("Ctrl+Alt+Q", 0x0002 | 0x0001 | 0x4000, 0x51),
            ("Ctrl+Alt+q", 0x0002 | 0x0001 | 0x4000, 0x51),
            ("Alt+0", 0x0001 | 0x4000, 0x30),
            ("Ctrl+9", 0x0002 | 0x4000, 0x39),
            ("F1", 0x4000, 0x70),
            ("Ctrl+F24", 0x0002 | 0x4000, 0x87),
            ("Ctrl+Alt+Enter", 0x0003 | 0x4000, 0x0D),
            ("Ctrl+Alt+Insert", 0x0003 | 0x4000, 0x2D),
            ("Ctrl+Alt+Up", 0x0003 | 0x4000, 0x26),
        ];
        for (text, modifiers, virtual_key) in cases {
            let combo = parse(text).unwrap();
            assert_eq!(combo.win32_modifiers(), modifiers, "{text}");
            assert_eq!(combo.virtual_key(), virtual_key, "{text}");
        }
        assert_eq!(
            HotkeyModifiers::CTRL | HotkeyModifiers::SHIFT,
            HotkeyModifiers::CTRL.union(HotkeyModifiers::SHIFT)
        );
        assert!(HotkeyModifiers::NONE.is_empty());
    }

    #[test]
    fn invalid_combinations_explain_what_is_wrong_in_chinese() {
        assert_eq!(parse("   "), Err(HotkeyComboError::Empty));
        assert_eq!(parse("Ctrl+"), Err(HotkeyComboError::EmptyPart));
        assert_eq!(parse("Ctrl++A"), Err(HotkeyComboError::EmptyPart));
        assert_eq!(parse("Ctrl+Alt"), Err(HotkeyComboError::MissingKey));
        assert_eq!(parse("Ctrl+A+B"), Err(HotkeyComboError::MultipleKeys));
        assert_eq!(
            parse("Ctrl+control+A"),
            Err(HotkeyComboError::DuplicateModifier("Ctrl".to_string()))
        );
        assert_eq!(
            parse("Hyper+A"),
            Err(HotkeyComboError::UnknownKey("Hyper".to_string()))
        );
        assert_eq!(
            parse("Ctrl+F25"),
            Err(HotkeyComboError::UnknownKey("F25".to_string()))
        );
        assert_eq!(
            parse("Ctrl+Alt+é"),
            Err(HotkeyComboError::UnknownKey("é".to_string()))
        );
        // Plain or Shift-only keys would swallow typing in every program.
        assert_eq!(parse("A"), Err(HotkeyComboError::MissingModifier));
        assert_eq!(parse("Shift+Space"), Err(HotkeyComboError::MissingModifier));
        assert_eq!(
            HotkeyCombo::new(HotkeyModifiers::SHIFT, HotkeyKey::SPACE),
            Err(HotkeyComboError::MissingModifier)
        );

        assert_eq!(
            HotkeyComboError::UnknownKey("Hyper".to_string()).to_string(),
            "无法识别的按键“Hyper”"
        );
        assert!(
            HotkeyComboError::MissingModifier
                .to_string()
                .contains("Ctrl、Alt 或 Win")
        );
    }

    #[test]
    fn key_constructors_cover_letters_digits_and_function_keys_only() {
        assert_eq!(HotkeyKey::letter('n'), HotkeyKey::from_name("N"));
        assert_eq!(HotkeyKey::letter('1'), None);
        assert_eq!(HotkeyKey::digit(10), None);
        assert_eq!(HotkeyKey::function(0), None);
        assert_eq!(HotkeyKey::function(25), None);
        assert_eq!(HotkeyKey::from_name("f"), HotkeyKey::letter('F'));
        assert_eq!(HotkeyKey::from_name("Fn"), None);
        assert!(HotkeyKey::from_name("F24").is_some_and(HotkeyKey::is_function_key));
        assert!(!HotkeyKey::SPACE.is_function_key());
        assert_eq!(HotkeyKey::SPACE.to_string(), "Space");
    }

    #[test]
    fn registration_errors_name_the_combination_in_chinese() {
        let combo = DEFAULT_QUICK_ENTRY_HOTKEY;
        let taken = HotkeyRegisterError::from_win32(combo, 1409);
        assert_eq!(taken, HotkeyRegisterError::AlreadyRegistered(combo));
        assert_eq!(
            taken.to_string(),
            "全局快捷键 Ctrl+Alt+Space 已被其他程序占用，暂时无法从任意位置唤出快速入口；窗口内仍可按 Ctrl+Shift+N 快速收集"
        );
        let other = HotkeyRegisterError::from_win32(combo, 87);
        assert_eq!(other, HotkeyRegisterError::System { combo, code: 87 });
        assert!(other.to_string().contains("Ctrl+Alt+Space"));
        assert!(other.to_string().contains("系统错误 87"));
        for err in [
            taken,
            other,
            HotkeyRegisterError::ListenerUnavailable(combo),
            HotkeyRegisterError::Unsupported(combo),
        ] {
            assert_eq!(err.combo(), combo);
            assert!(err.to_string().contains("Ctrl+Alt+Space"));
        }
    }

    #[test]
    fn signal_coalesces_requests_and_wakes_through_the_published_waker() {
        let signal = QuickEntrySignal::new();
        assert!(!signal.is_pending());
        assert!(!signal.take_request());
        assert!(!signal.wake(), "no waker before the first UI frame");

        // Two presses before the UI runs open quick entry once.
        let from_listener = signal.clone();
        from_listener.request();
        from_listener.request();
        assert!(signal.is_pending());
        assert!(signal.take_request());
        assert!(!signal.take_request());

        let wakes = Arc::new(AtomicUsize::new(0));
        let first = Arc::clone(&wakes);
        signal.publish_waker(|| {
            Waker::new(move || {
                first.fetch_add(1, Ordering::SeqCst);
            })
        });
        // Later publications keep the first waker.
        signal.publish_waker(|| panic!("the waker is only built once"));
        assert!(signal.has_waker());
        assert!(from_listener.wake());
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn restore_plan_never_unmaximizes_a_visible_window() {
        assert_eq!(plan_main_window_show(true, false), None);
        assert_eq!(
            plan_main_window_show(true, true),
            Some(ShowCommand::Restore)
        );
        // Minimized and then hidden to the tray: restoring also shows it.
        assert_eq!(
            plan_main_window_show(false, true),
            Some(ShowCommand::Restore)
        );
        assert_eq!(plan_main_window_show(false, false), Some(ShowCommand::Show));
    }

    #[test]
    fn main_window_is_the_winit_window_titled_fovea_even_when_hidden() {
        let visible_main = main_window_score("Window Class", "Fovea", true);
        let hidden_main = main_window_score("Window Class", "Fovea", false);
        let other_visible = main_window_score("Window Class", "设置", true);
        assert!(visible_main > hidden_main);
        assert!(
            hidden_main > other_visible,
            "a tray-hidden main window wins"
        );
        assert!(other_visible > 0);
        assert_eq!(
            main_window_score("Window Class", "设置", false),
            0,
            "a hidden helper window is never shown"
        );
        assert_eq!(
            main_window_score("Winit Thread Event Target", "Fovea", false),
            0
        );
        assert_eq!(main_window_score("Shell_TrayWnd", "", true), 0);
    }
}
