//! OmniFocus 4-inspired topbar "偏好设置" (Preferences) popover panel covering:
//!
//! 1. `F-82` Appearance theme mode (`跟随系统` / `浅色` / `深色`) via [`AppearanceModeUi`];
//! 2. `F-81` Default periodic review interval for newly created projects (`每 3 天` / `每 7 天` /
//!    `每 14 天` / `每 30 天` / `默认关闭` + custom `1..=365` days stepper/input);
//! 3. `F-03` System-wide quick-entry hotkey status badge (`Active` / `Conflict` / `Disabled`),
//!    conflict-free presets, custom chord input validated against [`crate::global_hotkey::HotkeyCombo`],
//!    disable toggle, and reset-to-default action.
//!
//! All state types are intentionally decoupled from `fovea-core` persistence types so this module
//! renders strictly from in-memory UI state with zero SQLite I/O and emits typed
//! [`PreferencesAction`] events for the host shell (`FoveaApp`) to apply and persist.

use cpui::accesskit::Role;
use cpui::{
    Appearance, Color, CursorIcon, Font, FontWeight, IconName, Key, Rect, Sizing, Style, Ui,
};
use fovea_core::domain::time::{DefaultTimes, ScheduleKind, TimeOfDay};
use fovea_core::{
    DEFAULT_REVIEW_INTERVAL_DAYS, GlobalReminderPrefs, STANDARD_REMINDER_LEAD_MINUTES,
    format_reminder_lead_short, format_reminder_lead_zh,
};

use crate::cleanup_grace::CleanUpMode;
use crate::global_hotkey::HotkeyCombo;
use crate::theme::Palette;
use crate::widgets::{canvas_activated, focusable_button_canvas};

/// Recommended logical width (px) for the topbar "偏好设置" popover.
pub const PREFERENCES_PANEL_WIDTH: f32 = 348.0;

/// Minimum allowed custom default review interval in days (`F-81`).
pub const REVIEW_INTERVAL_MIN_DAYS: u32 = 1;

/// Maximum allowed custom default review interval in days (`F-81`).
pub const REVIEW_INTERVAL_MAX_DAYS: u32 = 365;

/// Default periodic review interval (in days) applied to newly created projects (`7`).
pub const DEFAULT_NEW_PROJECT_REVIEW_DAYS: u32 = DEFAULT_REVIEW_INTERVAL_DAYS;

/// Quick default review-interval presets shown in the Preferences panel (`F-81`).
pub const DEFAULT_REVIEW_DAYS_PRESETS: [Option<u32>; 5] =
    [Some(3), Some(7), Some(14), Some(30), None];

/// Canonical string of Fovea's default global quick-entry hotkey (`Ctrl+Alt+Space`).
pub const DEFAULT_GLOBAL_HOTKEY_STR: &str = "Ctrl+Alt+Space";

/// One-click preset option for the global quick-entry hotkey (`F-03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeyPreset {
    /// Canonical hotkey string, or `None` to disable the global hotkey.
    pub combo: Option<&'static str>,
    /// Concise Simplified Chinese label displayed inside the preset pill.
    pub label: &'static str,
    /// Tooltip / description explaining this preset.
    pub description: &'static str,
}

/// Built-in conflict-free global quick-entry hotkey presets plus the explicit disable option.
pub const GLOBAL_HOTKEY_PRESETS: [HotkeyPreset; 5] = [
    HotkeyPreset {
        combo: Some("Ctrl+Alt+Space"),
        label: "Ctrl+Alt+Space（默认）",
        description: "默认推荐组合，避开 Windows 与中文输入法常用快捷键",
    },
    HotkeyPreset {
        combo: Some("Ctrl+Shift+Space"),
        label: "Ctrl+Shift+Space",
        description: "常用备选组合，适合默认快捷键被其他程序占用时切换",
    },
    HotkeyPreset {
        combo: Some("Alt+Shift+Space"),
        label: "Alt+Shift+Space",
        description: "备选组合，便于单手快速唤出桌面录入",
    },
    HotkeyPreset {
        combo: Some("Ctrl+Alt+N"),
        label: "Ctrl+Alt+N",
        description: "新建语义组合，与窗口内快速入口快捷键 Ctrl+Alt+N 相同",
    },
    HotkeyPreset {
        combo: None,
        label: "停用",
        description: "停用系统级全局热键，窗口内仍可按 Ctrl+Alt+N 快速收集",
    },
];

const COLOR_TRANSPARENT: Color = Color::hex(0x000000).alpha(0.0);
const COLOR_WHITE: Color = Color::hex(0xFFFFFF);

// ---------------------------------------------------------------------------
// 1. Appearance Mode (`F-82`)
// ---------------------------------------------------------------------------

/// Decoupled UI enum representing the desktop appearance mode (`F-82`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AppearanceModeUi {
    /// Automatically follow the Windows system light/dark appearance.
    #[default]
    System,
    /// Always render Fovea in its light appearance.
    Light,
    /// Always render Fovea in its dark appearance.
    Dark,
}

impl AppearanceModeUi {
    /// All appearance modes in segmented-control display order.
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    /// Short Simplified Chinese label shown on the 3-way segmented control.
    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "跟随系统",
            Self::Light => "浅色",
            Self::Dark => "深色",
        }
    }

    /// Descriptive Simplified Chinese explanation rendered beneath the segmented control.
    pub const fn description(self) -> &'static str {
        match self {
            Self::System => "自动跟随 Windows 系统深浅色设置",
            Self::Light => "固定使用清爽浅色外观",
            Self::Dark => "固定使用深色护眼外观",
        }
    }

    /// Semantic icon pairing for each appearance mode.
    pub const fn icon(self) -> IconName {
        match self {
            Self::System => IconName::Monitor,
            Self::Light => IconName::Sun,
            Self::Dark => IconName::Moon,
        }
    }

    /// Canonical wire string suitable for persistence.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    /// Parses a persisted appearance mode string case-insensitively.
    pub fn from_str_loose(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "system" | "auto" | "follow_system" => Some(Self::System),
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }

    /// Converts this UI appearance mode into CPUI's window [`Appearance`].
    pub const fn to_cpui_appearance(self) -> Appearance {
        match self {
            Self::System => Appearance::System,
            Self::Light => Appearance::Light,
            Self::Dark => Appearance::Dark,
        }
    }

    /// Converts CPUI's window [`Appearance`] into [`AppearanceModeUi`].
    pub const fn from_cpui_appearance(appearance: Appearance) -> Self {
        match appearance {
            Appearance::System => Self::System,
            Appearance::Light => Self::Light,
            Appearance::Dark => Self::Dark,
        }
    }
}

// ---------------------------------------------------------------------------
// 2. Global Hotkey Status (`F-03`)
// ---------------------------------------------------------------------------

/// Live registration status of the system-wide quick-entry hotkey (`F-03`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GlobalHotkeyStatusUi {
    /// Successfully registered with the OS; carries the canonical chord (e.g. `Ctrl+Alt+Space`).
    Active(String),
    /// Registration failed (occupied by another program or OS error); carries a Chinese reason.
    Conflict(String),
    /// Explicitly disabled by the user.
    Disabled,
}

impl Default for GlobalHotkeyStatusUi {
    fn default() -> Self {
        Self::Active(DEFAULT_GLOBAL_HOTKEY_STR.to_string())
    }
}

impl GlobalHotkeyStatusUi {
    /// Concise status pill text shown in the section header.
    pub const fn badge_label(&self) -> &'static str {
        match self {
            Self::Active(_) => "已生效",
            Self::Conflict(_) => "被占用",
            Self::Disabled => "已停用",
        }
    }

    /// Builds a status value from the currently configured combo and optional registration error.
    pub fn from_registration_result(combo: Option<&str>, conflict_error: Option<&str>) -> Self {
        match (combo, conflict_error) {
            (_, Some(err)) if !err.trim().is_empty() => Self::Conflict(err.trim().to_string()),
            (Some(active), _) if !active.trim().is_empty() => {
                Self::Active(active.trim().to_string())
            }
            _ => Self::Disabled,
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Preferences Panel State & Actions
// ---------------------------------------------------------------------------

/// In-memory UI state for the topbar "偏好设置" popover panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreferencesPanelState {
    /// Selected desktop appearance mode (`F-82`).
    pub appearance: AppearanceModeUi,
    /// Default periodic review interval (in days) for newly created projects (`None` = disabled).
    pub default_review_days: Option<u32>,
    /// Editable text buffer for custom default review interval days (`1..=365`).
    pub review_days_input: String,
    /// Whether the custom review-days text input held focus on the previous pass.
    pub review_days_was_focused: bool,
    /// Inline Simplified Chinese validation error for custom review-days input, if any.
    pub review_days_error: Option<String>,
    /// Currently configured global quick-entry hotkey chord (`None` = disabled).
    pub configured_hotkey: Option<String>,
    /// Current live OS registration status of the global hotkey.
    pub hotkey_status: GlobalHotkeyStatusUi,
    /// Editable text buffer for custom global hotkey chord input (e.g. `Ctrl+Alt+Q`).
    pub hotkey_input: String,
    /// Whether the custom hotkey text input held focus on the previous pass.
    pub hotkey_was_focused: bool,
    /// Inline Simplified Chinese validation error for custom hotkey input, if any.
    pub hotkey_error: Option<String>,
    /// Post-completion grace / Clean Up behavior (`OPT-02`).
    pub cleanup_mode: CleanUpMode,
    /// Workspace-wide fine-grained reminder defaults (`OPT-28`).
    pub reminder_prefs: GlobalReminderPrefs,
    /// Deferred reminder preference actions drained via [`Self::take_reminder_actions`] (`OPT-28`).
    pub pending_reminder_actions: Vec<PreferencesReminderAction>,
    /// Saved default times added to date-only defer / planned / due input.
    pub default_times: DefaultTimes,
    /// Editable `HH:MM` text buffers for the default times, in [`ScheduleKind::ALL`] order.
    pub default_time_inputs: [String; 3],
    /// Whether each default-time text input held focus on the previous pass.
    pub default_time_was_focused: [bool; 3],
    /// Inline Simplified Chinese validation error per default-time input, if any.
    pub default_time_errors: [Option<String>; 3],
    /// Deferred default-time actions drained via [`Self::take_date_time_actions`].
    pub pending_date_time_actions: Vec<PreferencesDateTimeAction>,
}

impl Default for PreferencesPanelState {
    fn default() -> Self {
        Self::new(
            AppearanceModeUi::System,
            Some(DEFAULT_NEW_PROJECT_REVIEW_DAYS),
            Some(DEFAULT_GLOBAL_HOTKEY_STR.to_string()),
            GlobalHotkeyStatusUi::default(),
        )
    }
}

impl PreferencesPanelState {
    /// Creates a new [`PreferencesPanelState`] with clamped review-day bounds and initialized
    /// text buffers.
    pub fn new(
        appearance: AppearanceModeUi,
        default_review_days: Option<u32>,
        configured_hotkey: Option<String>,
        hotkey_status: GlobalHotkeyStatusUi,
    ) -> Self {
        let clamped_days = default_review_days
            .map(|d| d.clamp(REVIEW_INTERVAL_MIN_DAYS, REVIEW_INTERVAL_MAX_DAYS));
        let review_days_input = clamped_days
            .unwrap_or(DEFAULT_NEW_PROJECT_REVIEW_DAYS)
            .to_string();
        let normalized_hotkey = configured_hotkey
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let hotkey_input = normalized_hotkey
            .clone()
            .unwrap_or_else(|| DEFAULT_GLOBAL_HOTKEY_STR.to_string());

        Self {
            appearance,
            default_review_days: clamped_days,
            review_days_input,
            review_days_was_focused: false,
            review_days_error: None,
            configured_hotkey: normalized_hotkey,
            hotkey_status,
            hotkey_input,
            hotkey_was_focused: false,
            hotkey_error: None,
            cleanup_mode: CleanUpMode::default(),
            reminder_prefs: GlobalReminderPrefs::default(),
            pending_reminder_actions: Vec::new(),
            default_times: DefaultTimes::FACTORY,
            default_time_inputs: ScheduleKind::ALL
                .map(|kind| DefaultTimes::FACTORY.for_kind(kind).to_string()),
            default_time_was_focused: [false; 3],
            default_time_errors: [None, None, None],
            pending_date_time_actions: Vec::new(),
        }
    }

    /// Sets the initial [`CleanUpMode`] (`OPT-02`).
    pub const fn with_cleanup_mode(mut self, cleanup_mode: CleanUpMode) -> Self {
        self.cleanup_mode = cleanup_mode;
        self
    }

    /// Synchronizes [`CleanUpMode`] from host-persisted settings.
    pub fn sync_cleanup_mode(&mut self, cleanup_mode: CleanUpMode) {
        self.cleanup_mode = cleanup_mode;
    }

    /// Sets the initial [`GlobalReminderPrefs`] (`OPT-28`).
    pub fn with_reminder_prefs(mut self, reminder_prefs: GlobalReminderPrefs) -> Self {
        self.reminder_prefs = reminder_prefs.normalized();
        self
    }

    /// Synchronizes [`GlobalReminderPrefs`] from host-persisted settings (`OPT-28`).
    pub fn sync_reminder_prefs(&mut self, reminder_prefs: GlobalReminderPrefs) {
        self.reminder_prefs = reminder_prefs.normalized();
    }

    /// Drains all pending reminder preference updates emitted during [`render_preferences_panel`]
    /// (`OPT-28`).
    pub fn take_reminder_actions(&mut self) -> Vec<PreferencesReminderAction> {
        std::mem::take(&mut self.pending_reminder_actions)
    }

    /// Sets the initial default times for date-only defer / planned / due input.
    pub fn with_default_times(mut self, default_times: DefaultTimes) -> Self {
        self.sync_default_times(default_times);
        self
    }

    /// Synchronizes the default times from host-persisted settings without clobbering a text
    /// input that is being edited or still shows a rejected draft.
    pub fn sync_default_times(&mut self, default_times: DefaultTimes) {
        self.default_times = default_times;
        for kind in ScheduleKind::ALL {
            let slot = default_time_slot(kind);
            if !self.default_time_was_focused[slot] && self.default_time_errors[slot].is_none() {
                self.default_time_inputs[slot] = default_times.for_kind(kind).to_string();
            }
        }
    }

    /// Returns `true` when one of the default-time text inputs held focus on the previous pass,
    /// so the host keeps global single-key shortcuts away from the digits being typed.
    pub fn has_focused_default_time_input(&self) -> bool {
        self.default_time_was_focused.contains(&true)
    }

    /// Drains all pending default-time updates emitted by the "日期与时间" section.
    pub fn take_date_time_actions(&mut self) -> Vec<PreferencesDateTimeAction> {
        std::mem::take(&mut self.pending_date_time_actions)
    }

    /// Commits the `kind` default-time text buffer: a valid `HH:MM` is normalized and, when it
    /// differs from the saved value, queued as a [`PreferencesDateTimeAction`]; an invalid one
    /// records an inline error and, with `revert_invalid`, restores the saved value.
    fn commit_default_time_input(&mut self, kind: ScheduleKind, revert_invalid: bool) {
        let slot = default_time_slot(kind);
        match parse_default_time_input(&self.default_time_inputs[slot]) {
            Ok(time) => {
                self.default_time_inputs[slot] = time.to_string();
                self.default_time_errors[slot] = None;
                if self.default_times.for_kind(kind) != time {
                    self.default_times = self.default_times.with_kind(kind, time);
                    self.pending_date_time_actions
                        .push(PreferencesDateTimeAction::SetDefaultTime { kind, time });
                }
            }
            Err(msg) => {
                if revert_invalid {
                    self.default_time_inputs[slot] = self.default_times.for_kind(kind).to_string();
                    self.default_time_errors[slot] = None;
                } else {
                    self.default_time_errors[slot] = Some(msg);
                }
            }
        }
    }

    /// Commits every default-time draft when the hosting popover closes, so a time typed just
    /// before dismissing the panel is not lost; invalid drafts fall back to the saved value.
    pub fn commit_default_time_inputs(&mut self) {
        for kind in ScheduleKind::ALL {
            self.commit_default_time_input(kind, true);
        }
    }

    /// Synchronizes state from host-persisted settings without clobbering any actively focused
    /// text input buffer.
    pub fn sync_from(
        &mut self,
        appearance: AppearanceModeUi,
        default_review_days: Option<u32>,
        configured_hotkey: Option<String>,
        hotkey_status: GlobalHotkeyStatusUi,
    ) {
        self.appearance = appearance;
        let clamped_days = default_review_days
            .map(|d| d.clamp(REVIEW_INTERVAL_MIN_DAYS, REVIEW_INTERVAL_MAX_DAYS));
        self.default_review_days = clamped_days;
        if !self.review_days_was_focused
            && self.review_days_error.is_none()
            && let Some(days) = clamped_days
        {
            self.review_days_input = days.to_string();
        }
        self.sync_hotkey_status(configured_hotkey, hotkey_status);
    }

    /// Updates the configured hotkey and live OS registration status without interrupting an
    /// actively focused custom hotkey input.
    pub fn sync_hotkey_status(
        &mut self,
        configured_hotkey: Option<String>,
        hotkey_status: GlobalHotkeyStatusUi,
    ) {
        let normalized = configured_hotkey
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self.configured_hotkey = normalized.clone();
        self.hotkey_status = hotkey_status;
        if !self.hotkey_was_focused
            && self.hotkey_error.is_none()
            && let Some(combo) = normalized
        {
            self.hotkey_input = combo;
        }
    }

    /// Resets transient input focus flags when the hosting popover closes.
    pub fn clear_focus_flags(&mut self) {
        self.review_days_was_focused = false;
        self.hotkey_was_focused = false;
        self.default_time_was_focused = [false; 3];
    }
}

/// Typed deferred action emitted by [`render_preferences_panel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreferencesAction {
    /// User switched the desktop appearance theme mode (`F-82`).
    SetAppearance(AppearanceModeUi),
    /// User updated the default periodic review interval for new projects (`F-81`).
    SetDefaultReviewDays(Option<u32>),
    /// User configured a new global quick-entry hotkey chord (`Some(canonical)`) or disabled it (`None`) (`F-03`).
    SetGlobalHotkey(Option<String>),
    /// User requested restoring the default global quick-entry hotkey (`Ctrl+Alt+Space`) (`F-03`).
    ResetGlobalHotkeyDefault,
    /// User updated the post-completion grace / Clean Up behavior (`OPT-02`).
    SetCleanUpMode(CleanUpMode),
}

/// Typed deferred reminder preference action emitted by the "通知与提醒" card (`OPT-28`).
///
/// Queued on [`PreferencesPanelState::pending_reminder_actions`] and drained via
/// [`PreferencesPanelState::take_reminder_actions`] so existing [`PreferencesAction`] matches
/// stay 100% compatible while Wave 4C wires SQLite persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreferencesReminderAction {
    /// Persist updated workspace-wide fine-grained reminder defaults.
    SetGlobalReminderPrefs(GlobalReminderPrefs),
}

/// Typed deferred action emitted by the "日期与时间" card.
///
/// Queued on [`PreferencesPanelState::pending_date_time_actions`] and drained via
/// [`PreferencesPanelState::take_date_time_actions`], mirroring [`PreferencesReminderAction`] so
/// existing [`PreferencesAction`] matches stay untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreferencesDateTimeAction {
    /// Persist `time` as the default time added to date-only `kind` input.
    SetDefaultTime { kind: ScheduleKind, time: TimeOfDay },
}

// ---------------------------------------------------------------------------
// 4. Formatting & Validation Helpers
// ---------------------------------------------------------------------------

/// Formats a default review interval (`Option<u32>`) in Simplified Chinese.
pub fn format_default_review_days(days: Option<u32>) -> String {
    match days {
        Some(d) => format!("每 {d} 天"),
        None => "默认关闭".to_string(),
    }
}

/// Parses and validates a custom default review interval input (`1..=365` days).
pub fn parse_default_review_days_input(raw: &str) -> Result<u32, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "默认回顾天数不能为空，请输入 {REVIEW_INTERVAL_MIN_DAYS} 至 {REVIEW_INTERVAL_MAX_DAYS} 的正整数。"
        ));
    }
    let parsed = trimmed.parse::<u32>().map_err(|_| {
        format!(
            "默认回顾天数格式无效，请输入 {REVIEW_INTERVAL_MIN_DAYS} 至 {REVIEW_INTERVAL_MAX_DAYS} 的正整数。"
        )
    })?;
    if !(REVIEW_INTERVAL_MIN_DAYS..=REVIEW_INTERVAL_MAX_DAYS).contains(&parsed) {
        return Err(format!(
            "默认回顾天数需在 {REVIEW_INTERVAL_MIN_DAYS} 至 {REVIEW_INTERVAL_MAX_DAYS} 天之间。"
        ));
    }
    Ok(parsed)
}

/// Index of `kind` in the per-kind default-time arrays of [`PreferencesPanelState`]
/// ([`ScheduleKind::ALL`] order: defer, planned, due).
const fn default_time_slot(kind: ScheduleKind) -> usize {
    match kind {
        ScheduleKind::Defer => 0,
        ScheduleKind::Planned => 1,
        ScheduleKind::Due => 2,
    }
}

/// Row label (also the text input's accessible name) of the default-time input for `kind`.
pub const fn default_time_label(kind: ScheduleKind) -> &'static str {
    match kind {
        ScheduleKind::Defer => "推迟日期默认时刻",
        ScheduleKind::Planned => "计划日期默认时刻",
        ScheduleKind::Due => "截止日期默认时刻",
    }
}

/// Parses and validates a default time of day typed as 24-hour `HH:MM`.
pub fn parse_default_time_input(raw: &str) -> Result<TimeOfDay, String> {
    TimeOfDay::parse(raw)
        .map_err(|_| "默认时刻格式无效，请输入 24 小时制的 HH:MM（如 09:30、17:00）。".to_string())
}

/// Parses and validates a custom global quick-entry hotkey string using [`HotkeyCombo`], requiring
/// at least one modifier key (`Ctrl`, `Alt`, or `Win`) plus a single valid primary key.
pub fn parse_global_hotkey_input(raw: &str) -> Result<HotkeyCombo, String> {
    let combo = raw.parse::<HotkeyCombo>().map_err(|err| err.to_string())?;
    if combo.modifiers().is_empty() {
        return Err(
            "全局热键必须包含修饰键（如 Ctrl、Alt 或 Win）与合法主键，例如 Ctrl+Alt+Q。"
                .to_string(),
        );
    }
    Ok(combo)
}

/// Validates a custom global hotkey string and returns its canonical display form
/// (e.g. `"ctrl+alt+q"` -> `"Ctrl+Alt+Q"`), or a user-facing Simplified Chinese error message.
pub fn validate_global_hotkey_input(raw: &str) -> Result<String, String> {
    parse_global_hotkey_input(raw).map(|combo| combo.to_string())
}

// ---------------------------------------------------------------------------
// 5. Topbar Preferences Panel Renderer
// ---------------------------------------------------------------------------

/// Renders the OmniFocus 4-styled topbar "偏好设置" popover panel (`F-82`, `F-81`, `F-03`).
pub fn render_preferences_panel(
    ui: &mut Ui<'_>,
    state: &mut PreferencesPanelState,
) -> Vec<PreferencesAction> {
    let palette = Palette::from_theme(&ui.theme());
    render_preferences_panel_with_palette(ui, &palette, state)
}

/// Crate-internal helper reusing an already-resolved [`Palette`].
pub(crate) fn render_preferences_panel_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut PreferencesPanelState,
) -> Vec<PreferencesAction> {
    let mut actions = Vec::new();
    let accent = palette.toolbar_active_fg;

    ui.column().w_fill().min_w(0).p(10).gap(10).children(|ui| {
        // Panel Header
        ui.row()
            .w_fill()
            .min_w(0)
            .justify_between()
            .items_center()
            .gap(8)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .gap(6)
                    .items_center()
                    .children(|ui| {
                        ui.icon(IconName::Settings).size(14).text_color(accent);
                        ui.text("偏好设置")
                            .w_fill()
                            .text_size(13)
                            .font_semibold()
                            .text_color(palette.text_primary)
                            .truncate();
                    });
                ui.row().items_center().layout_priority(1.0).children(|ui| {
                    ui.text("桌面端设置")
                        .text_size(11)
                        .text_color(palette.text_muted);
                });
            });

        // -------------------------------------------------------------------
        // Section 1: F-82 Appearance Theme Mode
        // -------------------------------------------------------------------
        render_appearance_section(ui, palette, accent, state, &mut actions);

        ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

        // -------------------------------------------------------------------
        // Section 2: F-81 Default Review Interval for New Projects
        // -------------------------------------------------------------------
        render_default_review_section(ui, palette, accent, state, &mut actions);

        ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

        // -------------------------------------------------------------------
        // Section 3: OPT-02 Post-Completion Grace / Clean Up Mode
        // -------------------------------------------------------------------
        render_cleanup_mode_section(ui, palette, accent, state, &mut actions);

        ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

        // -------------------------------------------------------------------
        // Section 4: F-03 Global Quick-Entry Hotkey
        // -------------------------------------------------------------------
        render_global_hotkey_section(ui, palette, accent, state, &mut actions);

        ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

        // -------------------------------------------------------------------
        // Section 5: OPT-28 Fine-Grained Local Notifications & Reminders
        // -------------------------------------------------------------------
        render_reminders_section(ui, palette, accent, state);

        ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

        // -------------------------------------------------------------------
        // Section 6: Default Times for Date-Only Input ("日期与时间")
        // -------------------------------------------------------------------
        render_default_times_section(ui, palette, accent, state);
    });

    actions
}

fn render_appearance_section(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    state: &mut PreferencesPanelState,
    actions: &mut Vec<PreferencesAction>,
) {
    ui.column().w_fill().min_w(0).gap(6).children(|ui| {
        ui.row()
            .w_fill()
            .min_w(0)
            .justify_between()
            .items_center()
            .gap(8)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .gap(5)
                    .items_center()
                    .children(|ui| {
                        ui.icon(state.appearance.icon()).size(13).text_color(accent);
                        ui.text("外观主题")
                            .w_fill()
                            .text_size(12)
                            .font_semibold()
                            .text_color(palette.text_primary)
                            .truncate();
                    });
                ui.row().items_center().layout_priority(1.0).children(|ui| {
                    ui.text(state.appearance.label())
                        .text_size(11)
                        .font_medium()
                        .text_color(accent);
                });
            });

        if let Some(next_mode) = appearance_segmented_control(ui, palette, accent, state.appearance)
            && next_mode != state.appearance
        {
            state.appearance = next_mode;
            actions.push(PreferencesAction::SetAppearance(next_mode));
        }

        ui.column()
            .w_fill()
            .min_w(0)
            .px(8)
            .py(5)
            .bg(palette.inspector_pill_bg)
            .border(1, palette.inspector_border)
            .rounded(6)
            .children(|ui| {
                ui.text(state.appearance.description())
                    .w_fill()
                    .text_size(11)
                    .text_color(palette.text_secondary);
            });
    });
}

fn render_default_review_section(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    state: &mut PreferencesPanelState,
    actions: &mut Vec<PreferencesAction>,
) {
    let summary = format_default_review_days(state.default_review_days);

    ui.column().w_fill().min_w(0).gap(6).children(|ui| {
        // Section Header
        ui.row()
            .w_fill()
            .min_w(0)
            .justify_between()
            .items_center()
            .gap(8)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .gap(5)
                    .items_center()
                    .children(|ui| {
                        ui.icon(IconName::Refresh).size(13).text_color(accent);
                        ui.text("新建项目默认回顾周期")
                            .w_fill()
                            .text_size(12)
                            .font_semibold()
                            .text_color(palette.text_primary)
                            .truncate();
                    });
                ui.row().items_center().layout_priority(1.0).children(|ui| {
                    let status_color = if state.default_review_days.is_some() {
                        accent
                    } else {
                        palette.text_muted
                    };
                    ui.text(&summary)
                        .text_size(11)
                        .font_semibold()
                        .text_color(status_color);
                });
            });

        // Quick Preset Pills (flow-wrapping for narrow widths / 150% DPI safety)
        ui.flow().w_fill().min_w(0).gap(5).children(|ui| {
            for &preset in &DEFAULT_REVIEW_DAYS_PRESETS {
                let label = format_default_review_days(preset);
                let aria = format!("默认回顾周期：{label}");
                let tip = match preset {
                    Some(d) => format!("将此后新建项目的默认回顾周期设为每 {d} 天"),
                    None => "此后新建项目默认不开启定期回顾".to_string(),
                };
                let selected = state.default_review_days == preset;
                if preset_pill_button(ui, palette, &label, &aria, &tip, selected, accent) {
                    state.review_days_error = None;
                    if let Some(days) = preset {
                        state.review_days_input = days.to_string();
                    }
                    if state.default_review_days != preset {
                        state.default_review_days = preset;
                        actions.push(PreferencesAction::SetDefaultReviewDays(preset));
                    }
                }
            }
        });

        // Custom Days Stepper + Numeric Input + Apply Button
        ui.row()
            .w_fill()
            .min_w(0)
            .justify_between()
            .items_center()
            .gap(6)
            .children(|ui| {
                ui.text("自定义天数")
                    .w_fill()
                    .text_size(11)
                    .text_color(palette.text_secondary)
                    .truncate();

                ui.row()
                    .gap(4)
                    .items_center()
                    .layout_priority(1.0)
                    .children(|ui| {
                        let minus_disabled = state
                            .default_review_days
                            .is_none_or(|d| d <= REVIEW_INTERVAL_MIN_DAYS);
                        if mini_stepper_button(
                            ui,
                            palette,
                            IconName::Minus,
                            "减少默认回顾天数",
                            "减少 1 天",
                            minus_disabled,
                        ) && let Some(current) = state.default_review_days
                        {
                            let next = current.saturating_sub(1).max(REVIEW_INTERVAL_MIN_DAYS);
                            state.default_review_days = Some(next);
                            state.review_days_input = next.to_string();
                            state.review_days_error = None;
                            actions.push(PreferencesAction::SetDefaultReviewDays(Some(next)));
                        }

                        let input_resp = ui
                            .text_input(&mut state.review_days_input)
                            .small()
                            .w(48)
                            .placeholder("7")
                            .aria_label("自定义默认回顾天数")
                            .response();
                        state.review_days_was_focused = input_resp.focused();

                        let plus_disabled = state
                            .default_review_days
                            .is_some_and(|d| d >= REVIEW_INTERVAL_MAX_DAYS);
                        if mini_stepper_button(
                            ui,
                            palette,
                            IconName::Plus,
                            "增加默认回顾天数",
                            "增加 1 天",
                            plus_disabled,
                        ) {
                            let next = match state.default_review_days {
                                Some(current) => {
                                    current.saturating_add(1).min(REVIEW_INTERVAL_MAX_DAYS)
                                }
                                None => DEFAULT_NEW_PROJECT_REVIEW_DAYS,
                            };
                            state.default_review_days = Some(next);
                            state.review_days_input = next.to_string();
                            state.review_days_error = None;
                            actions.push(PreferencesAction::SetDefaultReviewDays(Some(next)));
                        }

                        ui.text("天").text_size(11).text_color(palette.text_muted);

                        let apply_clicked = compact_action_button(
                            ui,
                            palette,
                            None,
                            "应用",
                            "应用默认回顾天数",
                            "应用输入的自定义默认回顾天数 (1~365)",
                            false,
                            true,
                            accent,
                            42.0,
                        );
                        if apply_clicked || input_resp.submitted() {
                            match parse_default_review_days_input(&state.review_days_input) {
                                Ok(parsed) => {
                                    state.review_days_input = parsed.to_string();
                                    state.review_days_error = None;
                                    if state.default_review_days != Some(parsed) {
                                        state.default_review_days = Some(parsed);
                                        actions.push(PreferencesAction::SetDefaultReviewDays(
                                            Some(parsed),
                                        ));
                                    }
                                }
                                Err(msg) => {
                                    state.review_days_error = Some(msg);
                                }
                            }
                        }
                    });
            });

        // Inline Validation Error
        if let Some(err) = &state.review_days_error {
            inline_error_banner(ui, palette, err);
        }

        // Scope Clarification
        ui.text("仅作用于此后新建的项目；已有项目可在各自项目检查器中单独调整回顾周期。")
            .w_fill()
            .text_size(11)
            .text_color(palette.text_muted);
    });
}

fn render_cleanup_mode_section(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    state: &mut PreferencesPanelState,
    actions: &mut Vec<PreferencesAction>,
) {
    ui.column().w_fill().min_w(0).gap(6).children(|ui| {
        ui.row()
            .w_fill()
            .min_w(0)
            .justify_between()
            .items_center()
            .gap(8)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .gap(5)
                    .items_center()
                    .children(|ui| {
                        ui.icon(IconName::Check).size(13).text_color(accent);
                        ui.text("完成后清理方式")
                            .w_fill()
                            .text_size(12)
                            .font_semibold()
                            .text_color(palette.text_primary)
                            .truncate();
                    });
                ui.row().items_center().layout_priority(1.0).children(|ui| {
                    ui.text(state.cleanup_mode.label())
                        .text_size(11)
                        .font_medium()
                        .text_color(accent);
                });
            });

        ui.flow().w_fill().min_w(0).gap(5).children(|ui| {
            for &mode in &CleanUpMode::ALL {
                // The mode a database without a saved choice starts in is marked like the
                // default hotkey preset.
                let label = if mode == CleanUpMode::default() {
                    format!("{}（默认）", mode.label())
                } else {
                    mode.label().to_string()
                };
                let aria = format!("完成后清理方式：{label}");
                let selected = state.cleanup_mode == mode;
                if preset_pill_button(
                    ui,
                    palette,
                    &label,
                    &aria,
                    mode.description(),
                    selected,
                    accent,
                ) && state.cleanup_mode != mode
                {
                    state.cleanup_mode = mode;
                    actions.push(PreferencesAction::SetCleanUpMode(mode));
                }
            }
        });

        ui.column()
            .w_fill()
            .min_w(0)
            .px(8)
            .py(5)
            .bg(palette.inspector_pill_bg)
            .border(1, palette.inspector_border)
            .rounded(6)
            .children(|ui| {
                ui.text(state.cleanup_mode.description())
                    .w_fill()
                    .text_size(11)
                    .text_color(palette.text_secondary);
            });
    });
}

fn render_global_hotkey_section(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    state: &mut PreferencesPanelState,
    actions: &mut Vec<PreferencesAction>,
) {
    let active_green = if palette.is_dark {
        Color::hex(0x4ADE80)
    } else {
        Color::hex(0x16A34A)
    };
    let conflict_fg = if palette.is_dark {
        Color::hex(0xF97066)
    } else {
        palette.overdue
    };

    ui.column().w_fill().min_w(0).gap(6).children(|ui| {
        // Section Header + Live Status Badge
        ui.row()
            .w_fill()
            .min_w(0)
            .justify_between()
            .items_center()
            .gap(8)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .gap(5)
                    .items_center()
                    .children(|ui| {
                        ui.icon(IconName::Keyboard).size(13).text_color(accent);
                        ui.text("全局快速录入热键")
                            .w_fill()
                            .text_size(12)
                            .font_semibold()
                            .text_color(palette.text_primary)
                            .truncate();
                    });

                ui.row().items_center().layout_priority(1.0).children(|ui| {
                    hotkey_status_badge(
                        ui,
                        palette,
                        &state.hotkey_status,
                        active_green,
                        conflict_fg,
                    );
                });
            });

        // Live Status Detail / Conflict Banner
        hotkey_status_banner(ui, palette, &state.hotkey_status, active_green, conflict_fg);

        // Quick Conflict-Free Presets + Disable Option
        ui.flow().w_fill().min_w(0).gap(5).children(|ui| {
            for preset in &GLOBAL_HOTKEY_PRESETS {
                let aria = format!("全局热键预设：{}", preset.label);
                let selected = match (preset.combo, state.configured_hotkey.as_deref()) {
                    (Some(p), Some(current)) => p.eq_ignore_ascii_case(current),
                    (None, None) => true,
                    _ => false,
                };
                if preset_pill_button(
                    ui,
                    palette,
                    preset.label,
                    &aria,
                    preset.description,
                    selected,
                    accent,
                ) {
                    state.hotkey_error = None;
                    match preset.combo {
                        Some(combo) => {
                            let changed = !state
                                .configured_hotkey
                                .as_deref()
                                .is_some_and(|c| c.eq_ignore_ascii_case(combo));
                            let in_conflict =
                                matches!(state.hotkey_status, GlobalHotkeyStatusUi::Conflict(_));
                            state.hotkey_input = combo.to_string();
                            if changed || in_conflict {
                                state.configured_hotkey = Some(combo.to_string());
                                actions.push(PreferencesAction::SetGlobalHotkey(Some(
                                    combo.to_string(),
                                )));
                            }
                        }
                        None => {
                            state.hotkey_status = GlobalHotkeyStatusUi::Disabled;
                            if state.configured_hotkey.is_some() {
                                state.configured_hotkey = None;
                                actions.push(PreferencesAction::SetGlobalHotkey(None));
                            }
                        }
                    }
                }
            }
        });

        // Custom Chord Text Input + Apply Hotkey Button
        ui.row()
            .w_fill()
            .min_w(0)
            .gap(6)
            .items_center()
            .children(|ui| {
                let input_resp = ui.column().w_fill().min_w(0).children(|ui| {
                    ui.text_input(&mut state.hotkey_input)
                        .small()
                        .w_fill()
                        .placeholder("输入组合键，如 Ctrl+Alt+Q")
                        .aria_label("自定义全局热键输入框")
                        .response()
                });
                state.hotkey_was_focused = input_resp.focused();

                ui.row().items_center().layout_priority(1.0).children(|ui| {
                    let apply_clicked = compact_action_button(
                        ui,
                        palette,
                        None,
                        "应用热键",
                        "应用热键",
                        "校验并应用输入的自定义全局快速录入热键",
                        false,
                        true,
                        accent,
                        64.0,
                    );
                    if apply_clicked || input_resp.submitted() {
                        match validate_global_hotkey_input(&state.hotkey_input) {
                            Ok(canonical) => {
                                state.hotkey_input = canonical.clone();
                                state.hotkey_error = None;
                                state.configured_hotkey = Some(canonical.clone());
                                actions.push(PreferencesAction::SetGlobalHotkey(Some(canonical)));
                            }
                            Err(msg) => {
                                state.hotkey_error = Some(msg);
                            }
                        }
                    }
                });
            });

        // Inline Validation Error for Custom Chord Input
        if let Some(err) = &state.hotkey_error {
            inline_error_banner(ui, palette, err);
        }

        // Helper Hint + Reset-to-Default Button
        let already_default_and_active = state
            .configured_hotkey
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case(DEFAULT_GLOBAL_HOTKEY_STR))
            && matches!(
                &state.hotkey_status,
                GlobalHotkeyStatusUi::Active(active)
                    if active.eq_ignore_ascii_case(DEFAULT_GLOBAL_HOTKEY_STR)
            );

        ui.row()
            .w_fill()
            .min_w(0)
            .justify_between()
            .items_center()
            .gap(8)
            .children(|ui| {
                ui.text("需包含修饰键（Ctrl / Alt / Win）与合法主键。")
                    .w_fill()
                    .text_size(11)
                    .text_color(palette.text_muted);

                ui.row().items_center().layout_priority(1.0).children(|ui| {
                    if compact_action_button(
                        ui,
                        palette,
                        Some(IconName::RotateCcw),
                        "恢复默认",
                        "恢复默认全局热键",
                        "恢复默认全局快速录入热键 Ctrl+Alt+Space",
                        already_default_and_active,
                        false,
                        accent,
                        78.0,
                    ) {
                        state.configured_hotkey = Some(DEFAULT_GLOBAL_HOTKEY_STR.to_string());
                        state.hotkey_input = DEFAULT_GLOBAL_HOTKEY_STR.to_string();
                        state.hotkey_error = None;
                        actions.push(PreferencesAction::ResetGlobalHotkeyDefault);
                    }
                });
            });
    });
}

fn render_reminders_section(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    state: &mut PreferencesPanelState,
) {
    let summary = state.reminder_prefs.summary_zh();
    let enabled = state.reminder_prefs.enabled;

    ui.column().w_fill().min_w(0).gap(6).children(|ui| {
        // Section header
        ui.row()
            .w_fill()
            .min_w(0)
            .justify_between()
            .items_center()
            .gap(8)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .gap(5)
                    .items_center()
                    .children(|ui| {
                        ui.icon(IconName::Bell).size(13).text_color(if enabled {
                            accent
                        } else {
                            palette.text_muted
                        });
                        ui.text("通知与提醒")
                            .w_fill()
                            .text_size(12)
                            .font_semibold()
                            .text_color(palette.text_primary)
                            .truncate();
                    });
                ui.row().items_center().layout_priority(1.0).children(|ui| {
                    ui.text(&summary)
                        .text_size(11)
                        .font_medium()
                        .text_color(if enabled { accent } else { palette.text_muted });
                });
            });

        // Master enable switch + default trigger toggles
        ui.flow().w_fill().min_w(0).gap(5).children(|ui| {
            let master_label = if enabled {
                "本地提醒：已开启"
            } else {
                "本地提醒：已关闭"
            };
            if preset_pill_button(
                ui,
                palette,
                master_label,
                "全局本地提醒开关",
                "开启或关闭全局默认本地桌面提醒（单任务仍可自定义覆写）",
                enabled,
                accent,
            ) {
                state.reminder_prefs.enabled = !state.reminder_prefs.enabled;
                state.pending_reminder_actions.push(
                    PreferencesReminderAction::SetGlobalReminderPrefs(
                        state.reminder_prefs.normalized(),
                    ),
                );
            }

            if enabled {
                for &lead in &STANDARD_REMINDER_LEAD_MINUTES {
                    let short = format_reminder_lead_short(lead);
                    let label = format!("截止前 {short}");
                    let zh = format_reminder_lead_zh(lead);
                    let aria = format!("默认提醒：提前 {zh}");
                    let tip = format!("默认在任务截止前 {zh} 触发本地提醒");
                    let selected = state.reminder_prefs.has_before_due_lead(lead);
                    if preset_pill_button(ui, palette, &label, &aria, &tip, selected, accent) {
                        state.reminder_prefs.toggle_before_due_lead(lead);
                        state.pending_reminder_actions.push(
                            PreferencesReminderAction::SetGlobalReminderPrefs(
                                state.reminder_prefs.normalized(),
                            ),
                        );
                    }
                }

                let defer_selected = state.reminder_prefs.notify_on_defer;
                if preset_pill_button(
                    ui,
                    palette,
                    "推迟到达",
                    "默认提醒：推迟到达",
                    "任务达到推迟时间变为可执行时触发本地提醒",
                    defer_selected,
                    accent,
                ) {
                    state.reminder_prefs.notify_on_defer = !state.reminder_prefs.notify_on_defer;
                    state.pending_reminder_actions.push(
                        PreferencesReminderAction::SetGlobalReminderPrefs(
                            state.reminder_prefs.normalized(),
                        ),
                    );
                }

                let planned_selected = state.reminder_prefs.notify_on_planned;
                if preset_pill_button(
                    ui,
                    palette,
                    "计划到达",
                    "默认提醒：计划到达",
                    "任务达到计划日期时间时触发本地提醒",
                    planned_selected,
                    accent,
                ) {
                    state.reminder_prefs.notify_on_planned =
                        !state.reminder_prefs.notify_on_planned;
                    state.pending_reminder_actions.push(
                        PreferencesReminderAction::SetGlobalReminderPrefs(
                            state.reminder_prefs.normalized(),
                        ),
                    );
                }
            }
        });
    });
}

fn render_default_times_section(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    state: &mut PreferencesPanelState,
) {
    ui.column().w_fill().min_w(0).gap(6).children(|ui| {
        // Section header
        ui.row()
            .w_fill()
            .min_w(0)
            .gap(5)
            .items_center()
            .children(|ui| {
                ui.icon(IconName::Clock).size(13).text_color(accent);
                ui.text("日期与时间")
                    .w_fill()
                    .text_size(12)
                    .font_semibold()
                    .text_color(palette.text_primary)
                    .truncate();
            });

        ui.text("只输入日期（如 明天、12/20、+3d）时，自动补上这里设定的默认时刻。")
            .w_fill()
            .text_size(11)
            .text_color(palette.text_secondary);

        // One `HH:MM` input per schedule kind, committed on Enter or when focus leaves it.
        for kind in ScheduleKind::ALL {
            let slot = default_time_slot(kind);
            let label = default_time_label(kind);
            let input_resp = ui.key(("preferences_default_time", slot), |ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .justify_between()
                    .items_center()
                    .gap(6)
                    .children(|ui| {
                        ui.text(label)
                            .w_fill()
                            .text_size(11)
                            .text_color(palette.text_secondary)
                            .truncate();
                        ui.row().items_center().layout_priority(1.0).children(|ui| {
                            ui.text_input(&mut state.default_time_inputs[slot])
                                .small()
                                .w(64)
                                .placeholder("HH:MM")
                                .aria_label(label)
                                .response()
                        })
                    })
            });

            let focused = input_resp.focused();
            let blurred = state.default_time_was_focused[slot] && !focused;
            state.default_time_was_focused[slot] = focused;
            if input_resp.changed() {
                state.default_time_errors[slot] = None;
            }
            if input_resp.submitted() {
                state.commit_default_time_input(kind, false);
            } else if blurred {
                state.commit_default_time_input(kind, true);
            }
        }

        // Inline validation error
        if let Some(err) = state.default_time_errors.iter().flatten().next() {
            inline_error_banner(ui, palette, err);
        }

        // Scope clarification
        ui.text("写明的时刻始终优先；已保存的日期时间不会因此改变。")
            .w_fill()
            .text_size(11)
            .text_color(palette.text_muted);
    });
}

// ---------------------------------------------------------------------------
// 6. Internal Sub-Widgets
// ---------------------------------------------------------------------------

fn appearance_segmented_control(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    current: AppearanceModeUi,
) -> Option<AppearanceModeUi> {
    let mut chosen = None;
    ui.row()
        .w_fill()
        .min_w(0)
        .h(30)
        .p(2)
        .bg(palette.inspector_field_bg)
        .rounded(8)
        .items_center()
        .children(|ui| {
            for (idx, &mode) in AppearanceModeUi::ALL.iter().enumerate() {
                if idx > 0 {
                    let prev_active = AppearanceModeUi::ALL[idx - 1] == current;
                    let this_active = mode == current;
                    let div_color = if prev_active || this_active {
                        COLOR_TRANSPARENT
                    } else {
                        palette.inspector_seg_divider
                    };
                    ui.container(Style::default().w(1).h(14).bg(div_color));
                }
                let label = mode.label();
                let aria = format!("外观主题：{label}");
                let active = mode == current;
                if appearance_segment_button(
                    ui,
                    palette,
                    accent,
                    mode.icon(),
                    label,
                    &aria,
                    mode.description(),
                    active,
                ) {
                    chosen = Some(mode);
                }
            }
        });
    chosen
}

#[allow(clippy::too_many_arguments)]
fn appearance_segment_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    icon: IconName,
    text: &str,
    aria_label: &str,
    tooltip: &str,
    active: bool,
) -> bool {
    const HEIGHT: f32 = 26.0;
    let resp = focusable_button_canvas(ui, Sizing::FILL, HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if active { "已选中" } else { text })
        .rounded(6)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { 88.0 };
            let h = if raw_h > 1.0 { raw_h } else { HEIGHT };
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();

            if active {
                let fill = if pressed {
                    accent.mix(COLOR_WHITE, 0.14)
                } else if hovered {
                    accent.mix(COLOR_WHITE, 0.08)
                } else {
                    accent
                };
                p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, fill);
            } else if pressed {
                p.rounded(
                    Rect::new(0.0, 0.0, w, h),
                    6.0,
                    palette.inspector_seg_pressed_bg,
                );
            } else if hovered {
                p.rounded(
                    Rect::new(0.0, 0.0, w, h),
                    6.0,
                    palette.inspector_seg_hover_bg,
                );
            }

            let fg = if active {
                COLOR_WHITE
            } else {
                palette.text_primary
            };
            let font = if active {
                Font::ui(11.0).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(11.0).weight(FontWeight::MEDIUM)
            };
            let tw = p.measure(font, text);
            let icon_size = 12.0;
            let icon_gap = 4.0;
            let combined_w = icon_size + icon_gap + tw;
            let ty = ((h - 13.0) / 2.0).max(2.0);

            if combined_w + 6.0 <= w {
                let start_x = ((w - combined_w) / 2.0).max(3.0);
                p.icon(
                    icon,
                    Rect::new(start_x, (h - icon_size) / 2.0, icon_size, icon_size),
                    fg,
                );
                p.text(font, (start_x + icon_size + icon_gap, ty), text, fg);
            } else {
                let tx = ((w - tw) / 2.0).max(2.0);
                p.text(font, (tx, ty), text, fg);
            }
        });

    if resp.rect().w <= 0.0 {
        ui.request_repaint();
    }
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, false)
}

fn hotkey_status_badge(
    ui: &mut Ui<'_>,
    palette: &Palette,
    status: &GlobalHotkeyStatusUi,
    active_green: Color,
    conflict_fg: Color,
) {
    let (dot_color, text_color, bg, border) = match status {
        GlobalHotkeyStatusUi::Active(_) => (
            active_green,
            active_green,
            active_green.alpha(if palette.is_dark { 0.16 } else { 0.11 }),
            active_green.alpha(0.38),
        ),
        GlobalHotkeyStatusUi::Conflict(_) => (
            conflict_fg,
            conflict_fg,
            conflict_fg.alpha(if palette.is_dark { 0.18 } else { 0.12 }),
            conflict_fg.alpha(0.45),
        ),
        GlobalHotkeyStatusUi::Disabled => (
            palette.text_muted,
            palette.text_secondary,
            palette.inspector_pill_bg,
            palette.inspector_border,
        ),
    };

    ui.row()
        .px(7)
        .py(2)
        .gap(5)
        .items_center()
        .bg(bg)
        .border(1, border)
        .rounded(999)
        .children(|ui| {
            ui.canvas(7, 7).paint(|p| {
                p.rounded(Rect::new(0.5, 0.5, 6.0, 6.0), 3.0, dot_color);
            });
            ui.text(status.badge_label())
                .text_size(10.5)
                .font_semibold()
                .text_color(text_color);
        });
}

fn hotkey_status_banner(
    ui: &mut Ui<'_>,
    palette: &Palette,
    status: &GlobalHotkeyStatusUi,
    active_green: Color,
    conflict_fg: Color,
) {
    match status {
        GlobalHotkeyStatusUi::Active(combo) => {
            ui.row()
                .w_fill()
                .min_w(0)
                .px(8)
                .py(6)
                .gap(7)
                .items_center()
                .bg(active_green.alpha(if palette.is_dark { 0.13 } else { 0.08 }))
                .border(1, active_green.alpha(0.32))
                .rounded(6)
                .children(|ui| {
                    ui.canvas(8, 8).paint(|p| {
                        p.rounded(Rect::new(0.5, 0.5, 7.0, 7.0), 3.5, active_green);
                    });
                    ui.column().w_fill().min_w(0).gap(1).children(|ui| {
                        ui.text(format!("当前已生效：{combo}"))
                            .w_fill()
                            .text_size(11.5)
                            .font_semibold()
                            .text_color(palette.text_primary);
                        ui.text("可从桌面任意位置一键唤出收件箱快速录入。")
                            .w_fill()
                            .text_size(10.5)
                            .text_color(palette.text_secondary);
                    });
                });
        }
        GlobalHotkeyStatusUi::Conflict(reason) => {
            let banner_bg = if palette.is_dark {
                conflict_fg.alpha(0.16)
            } else {
                Color::hex(0xFEF3F2)
            };
            let banner_border = conflict_fg.alpha(if palette.is_dark { 0.48 } else { 0.42 });
            ui.row()
                .w_fill()
                .min_w(0)
                .px(8)
                .py(7)
                .gap(7)
                .items_start()
                .bg(banner_bg)
                .border(1, banner_border)
                .rounded(6)
                .children(|ui| {
                    ui.icon(IconName::Warning).size(14).text_color(conflict_fg);
                    ui.column().w_fill().min_w(0).gap(2).children(|ui| {
                        ui.text("全局热键冲突或被其他程序占用")
                            .w_fill()
                            .text_size(11.5)
                            .font_semibold()
                            .text_color(conflict_fg);
                        ui.text(reason)
                            .w_fill()
                            .text_size(10.5)
                            .text_color(palette.text_primary);
                    });
                });
        }
        GlobalHotkeyStatusUi::Disabled => {
            ui.column()
                .w_fill()
                .min_w(0)
                .px(8)
                .py(6)
                .bg(palette.inspector_pill_bg)
                .border(1, palette.inspector_border)
                .rounded(6)
                .children(|ui| {
                    ui.text("已停用全局快速录入热键，窗口内仍可使用 Ctrl+Alt+N。")
                        .w_fill()
                        .text_size(11)
                        .text_color(palette.text_secondary);
                });
        }
    }
}

fn inline_error_banner(ui: &mut Ui<'_>, palette: &Palette, message: &str) {
    let err_fg = palette.overdue;
    let err_bg = if palette.is_dark {
        err_fg.alpha(0.15)
    } else {
        Color::hex(0xFEF3F2)
    };
    ui.row()
        .w_fill()
        .min_w(0)
        .px(8)
        .py(5)
        .gap(6)
        .items_start()
        .bg(err_bg)
        .border(1, err_fg.alpha(0.40))
        .rounded(6)
        .children(|ui| {
            ui.icon(IconName::Alert).size(13).text_color(err_fg);
            ui.text(message).w_fill().text_size(10.5).text_color(err_fg);
        });
}

fn estimate_pill_width(label: &str, padding: f32) -> f32 {
    let text_px: f32 = label
        .chars()
        .map(|ch| if ch.is_ascii() { 6.8 } else { 11.6 })
        .sum();
    (text_px + padding).ceil().max(42.0)
}

fn preset_pill_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    label: &str,
    aria_label: &str,
    tooltip: &str,
    selected: bool,
    accent: Color,
) -> bool {
    let width = estimate_pill_width(label, 16.0);
    const HEIGHT: f32 = 24.0;
    let resp = focusable_button_canvas(ui, width, HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if selected { "已选中" } else { "未选中" })
        .rounded(6)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { width };
            let h = if raw_h > 1.0 { raw_h } else { HEIGHT };
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            let (bg, border, fg) = if selected {
                let fill = if pressed {
                    accent.mix(COLOR_WHITE, 0.14)
                } else if hovered {
                    accent.mix(COLOR_WHITE, 0.08)
                } else {
                    accent
                };
                (fill, accent, COLOR_WHITE)
            } else {
                let fill = if pressed {
                    palette.inspector_seg_pressed_bg
                } else if hovered {
                    palette.inspector_seg_hover_bg
                } else {
                    palette.inspector_pill_bg
                };
                (fill, palette.inspector_border, palette.text_primary)
            };

            p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, border);
            p.rounded(
                Rect::new(1.0, 1.0, (w - 2.0).max(0.0), (h - 2.0).max(0.0)),
                5.0,
                bg,
            );
            let font = if selected {
                Font::ui(11.0).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(11.0).weight(FontWeight::MEDIUM)
            };
            let tw = p.measure(font, label);
            let tx = ((w - tw) / 2.0).max(3.0);
            let ty = ((h - 13.0) / 2.0).max(2.0);
            p.text(font, (tx, ty), label, fg);
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, false)
}

fn mini_stepper_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    icon: IconName,
    aria_label: &str,
    tooltip: &str,
    disabled: bool,
) -> bool {
    const SIZE: f32 = 24.0;
    let resp = focusable_button_canvas(ui, SIZE, SIZE, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if disabled { "禁用" } else { "可用" })
        .rounded(5)
        .paint(|p| {
            let hovered = !disabled && p.response().hovered();
            let pressed = !disabled && p.response().pressed();
            let bg = if pressed {
                palette.inspector_seg_pressed_bg
            } else if hovered {
                palette.inspector_seg_hover_bg
            } else {
                palette.inspector_field_bg
            };
            p.rounded(Rect::new(0.0, 0.0, SIZE, SIZE), 5.0, bg);
            let fg = if disabled {
                palette.toolbar_icon_muted
            } else {
                palette.text_primary
            };
            p.icon(icon, Rect::new(6.0, 6.0, 12.0, 12.0), fg);
        });
    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, disabled)
}

#[allow(clippy::too_many_arguments)]
fn compact_action_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    icon: Option<IconName>,
    label: &str,
    aria_label: &str,
    tooltip: &str,
    disabled: bool,
    primary: bool,
    accent: Color,
    width: f32,
) -> bool {
    const HEIGHT: f32 = 24.0;
    let resp = focusable_button_canvas(ui, width, HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if disabled { "禁用" } else { "可用" })
        .rounded(6)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { width };
            let h = if raw_h > 1.0 { raw_h } else { HEIGHT };
            let hovered = !disabled && p.response().hovered();
            let pressed = !disabled && p.response().pressed();

            let (bg, border, fg) = if disabled {
                (
                    palette.inspector_pill_bg.alpha(0.65),
                    palette.inspector_border.alpha(0.65),
                    palette.toolbar_icon_muted,
                )
            } else if primary {
                let fill = if pressed {
                    accent.mix(COLOR_WHITE, 0.14)
                } else if hovered {
                    accent.mix(COLOR_WHITE, 0.08)
                } else {
                    accent
                };
                (fill, accent, COLOR_WHITE)
            } else {
                let fill = if pressed {
                    palette.inspector_seg_pressed_bg
                } else if hovered {
                    palette.inspector_seg_hover_bg
                } else {
                    palette.inspector_pill_bg
                };
                (fill, palette.inspector_border, palette.text_primary)
            };

            p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, border);
            p.rounded(
                Rect::new(1.0, 1.0, (w - 2.0).max(0.0), (h - 2.0).max(0.0)),
                5.0,
                bg,
            );

            let font = if primary {
                Font::ui(11.0).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(11.0).weight(FontWeight::MEDIUM)
            };
            let tw = p.measure(font, label);
            let ty = ((h - 13.0) / 2.0).max(2.0);
            if let Some(icon_name) = icon {
                let icon_size = 11.0;
                let gap = 4.0;
                let total_w = icon_size + gap + tw;
                let start_x = ((w - total_w) / 2.0).max(4.0);
                p.icon(
                    icon_name,
                    Rect::new(start_x, (h - icon_size) / 2.0, icon_size, icon_size),
                    fg,
                );
                p.text(font, (start_x + icon_size + gap, ty), label, fg);
            } else {
                let tx = ((w - tw) / 2.0).max(3.0);
                p.text(font, (tx, ty), label, fg);
            }
        });

    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, disabled)
}

// ---------------------------------------------------------------------------
// 7. Comprehensive Unit & `cpui::Offscreen` Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{App, Appearance, Context, Key, Locale, Offscreen, Theme, Ui};

    use super::{
        AppearanceModeUi, DEFAULT_GLOBAL_HOTKEY_STR, DEFAULT_NEW_PROJECT_REVIEW_DAYS,
        GLOBAL_HOTKEY_PRESETS, GlobalHotkeyStatusUi, PREFERENCES_PANEL_WIDTH, PreferencesAction,
        PreferencesPanelState, REVIEW_INTERVAL_MAX_DAYS, REVIEW_INTERVAL_MIN_DAYS,
        format_default_review_days, parse_default_review_days_input, parse_global_hotkey_input,
        render_preferences_panel, validate_global_hotkey_input,
    };

    struct PreferencesHarness {
        width: f32,
        state: PreferencesPanelState,
        actions: Vec<PreferencesAction>,
    }

    impl PreferencesHarness {
        fn new(width: f32, state: PreferencesPanelState) -> Self {
            Self {
                width,
                state,
                actions: Vec::new(),
            }
        }
    }

    impl App for PreferencesHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            ui.column().w(self.width).children(|ui| {
                self.actions
                    .extend(render_preferences_panel(ui, &mut self.state));
            });
        }
    }

    fn new_headless_context(theme: Theme) -> Context {
        let mut ctx = Context::new(theme);
        ctx.set_locale(Locale::zh_cn());
        ctx
    }

    fn settle_frames(ctx: &mut Context, target: &mut Offscreen, app: &mut PreferencesHarness) {
        ctx.input.pointer = None;
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.input.down = false;
        for _ in 0..2 {
            assert!(ctx.frame(target, app).drawn);
        }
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

    fn has_label_containing(ctx: &Context, needle: &str) -> bool {
        let tree = ctx.accessibility();
        tree.nodes.iter().any(|(_, node)| {
            node.role() == Role::Label && node.value().is_some_and(|v| v.contains(needle))
        })
    }

    fn click_node(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut PreferencesHarness,
        role: Role,
        label: &str,
    ) {
        let bounds = find_node_bounds(ctx, role, label)
            .unwrap_or_else(|| panic!("expected node ({role:?}, '{label}') to exist"));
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
        settle_frames(ctx, target, app);
    }

    fn replace_text_input(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut PreferencesHarness,
        aria_label: &str,
        text: &str,
        submit_enter: bool,
    ) {
        let bounds = find_node_bounds(ctx, Role::TextInput, aria_label)
            .unwrap_or_else(|| panic!("expected TextInput '{aria_label}' to exist"));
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

        ctx.input.pointer = None;
        ctx.input.keys.push(Key::SelectAll);
        ctx.input.keys.push(Key::Backspace);
        assert!(ctx.frame(target, app).drawn);

        ctx.input.text.push_str(text);
        if submit_enter {
            ctx.input.keys.push(Key::Enter);
        }
        assert!(ctx.frame(target, app).drawn);
        settle_frames(ctx, target, app);
    }

    #[test]
    fn appearance_mode_labels_descriptions_wire_and_cpui_roundtrip() {
        for mode in AppearanceModeUi::ALL {
            assert_eq!(
                AppearanceModeUi::from_str_loose(mode.as_str()),
                Some(mode),
                "wire roundtrip failed for {mode:?}"
            );
            assert_eq!(
                AppearanceModeUi::from_cpui_appearance(mode.to_cpui_appearance()),
                mode,
                "CPUI Appearance roundtrip failed for {mode:?}"
            );
            assert!(!mode.label().is_empty());
            assert!(!mode.description().is_empty());
        }
        assert_eq!(
            AppearanceModeUi::System.to_cpui_appearance(),
            Appearance::System
        );
        assert_eq!(
            AppearanceModeUi::Light.to_cpui_appearance(),
            Appearance::Light
        );
        assert_eq!(
            AppearanceModeUi::Dark.to_cpui_appearance(),
            Appearance::Dark
        );
        assert_eq!(
            AppearanceModeUi::from_str_loose("AUTO"),
            Some(AppearanceModeUi::System)
        );
        assert_eq!(AppearanceModeUi::from_str_loose("unknown"), None);
    }

    #[test]
    fn review_days_validation_accepts_bounds_and_rejects_invalid_values() {
        assert_eq!(
            parse_default_review_days_input("1").unwrap(),
            REVIEW_INTERVAL_MIN_DAYS
        );
        assert_eq!(parse_default_review_days_input("  14 ").unwrap(), 14);
        assert_eq!(
            parse_default_review_days_input("365").unwrap(),
            REVIEW_INTERVAL_MAX_DAYS
        );
        assert_eq!(format_default_review_days(Some(7)), "每 7 天");
        assert_eq!(format_default_review_days(None), "默认关闭");

        for invalid in ["", "   ", "0", "366", "-3", "abc", "7.5", "9999"] {
            let err = parse_default_review_days_input(invalid)
                .expect_err(&format!("expected '{invalid}' to be rejected"));
            assert!(
                err.contains("默认回顾天数"),
                "error message should be in Chinese: {err}"
            );
        }
    }

    #[test]
    fn global_hotkey_validation_reuses_parser_and_requires_modifier_plus_key() {
        assert_eq!(
            validate_global_hotkey_input("ctrl+alt+space").unwrap(),
            "Ctrl+Alt+Space"
        );
        assert_eq!(
            validate_global_hotkey_input("  alt + ctrl + q ").unwrap(),
            "Ctrl+Alt+Q"
        );
        assert_eq!(
            validate_global_hotkey_input("Win+Shift+F12").unwrap(),
            "Win+Shift+F12"
        );
        let parsed = parse_global_hotkey_input("Alt+Shift+Space").expect("valid preset");
        assert_eq!(parsed.to_string(), "Alt+Shift+Space");

        // All non-None built-in presets must pass validation cleanly.
        for preset in GLOBAL_HOTKEY_PRESETS {
            if let Some(combo) = preset.combo {
                assert_eq!(validate_global_hotkey_input(combo).unwrap(), combo);
            }
        }

        // Invalid strings (empty, bare keys without modifiers, missing key, duplicates, unknown).
        for invalid in [
            "",
            "   ",
            "Space",
            "Q",
            "F8",
            "Shift+Q",
            "Ctrl+Alt",
            "Ctrl+Alt+",
            "Ctrl++Q",
            "Ctrl+Ctrl+Q",
            "Ctrl+Alt+NotAKey",
            "Ctrl+Alt+A+B",
        ] {
            let err = validate_global_hotkey_input(invalid)
                .expect_err(&format!("expected '{invalid}' to be rejected"));
            assert!(
                !err.is_empty(),
                "expected non-empty Chinese validation error"
            );
        }
    }

    #[test]
    fn preferences_state_sync_respects_focus_and_clamps_review_bounds() {
        let mut state = PreferencesPanelState::new(
            AppearanceModeUi::Dark,
            Some(0),
            Some("  Ctrl+Alt+N ".to_string()),
            GlobalHotkeyStatusUi::from_registration_result(Some("Ctrl+Alt+N"), None),
        );
        assert_eq!(state.default_review_days, Some(REVIEW_INTERVAL_MIN_DAYS));
        assert_eq!(state.review_days_input, "1");
        assert_eq!(state.configured_hotkey.as_deref(), Some("Ctrl+Alt+N"));
        assert_eq!(
            state.hotkey_status,
            GlobalHotkeyStatusUi::Active("Ctrl+Alt+N".to_string())
        );

        // When inputs are focused, syncing from host must not overwrite in-progress typing.
        state.review_days_was_focused = true;
        state.review_days_input = "42".to_string();
        state.hotkey_was_focused = true;
        state.hotkey_input = "Ctrl+Alt+Q".to_string();
        state.sync_from(
            AppearanceModeUi::Light,
            Some(999),
            Some("Ctrl+Shift+Space".to_string()),
            GlobalHotkeyStatusUi::Active("Ctrl+Shift+Space".to_string()),
        );
        assert_eq!(state.appearance, AppearanceModeUi::Light);
        assert_eq!(state.default_review_days, Some(REVIEW_INTERVAL_MAX_DAYS));
        assert_eq!(state.review_days_input, "42");
        assert_eq!(state.hotkey_input, "Ctrl+Alt+Q");

        // Once focus flags clear, subsequent sync updates text inputs cleanly.
        state.clear_focus_flags();
        state.sync_from(
            AppearanceModeUi::System,
            Some(14),
            Some("Ctrl+Alt+Space".to_string()),
            GlobalHotkeyStatusUi::Active("Ctrl+Alt+Space".to_string()),
        );
        assert_eq!(state.review_days_input, "14");
        assert_eq!(state.hotkey_input, "Ctrl+Alt+Space");
    }

    #[test]
    fn offscreen_appearance_three_state_switch_in_light_and_dark_themes() {
        for theme in [Theme::light(), Theme::dark()] {
            let mut ctx = new_headless_context(theme);
            let mut target = Offscreen::new(400.0, 900.0, 1.0).expect("offscreen init");
            let mut app =
                PreferencesHarness::new(PREFERENCES_PANEL_WIDTH, PreferencesPanelState::default());
            settle_frames(&mut ctx, &mut target, &mut app);

            assert_eq!(app.state.appearance, AppearanceModeUi::System);
            assert!(has_label_text(&ctx, "自动跟随 Windows 系统深浅色设置"));

            click_node(
                &mut ctx,
                &mut target,
                &mut app,
                Role::Button,
                "外观主题：浅色",
            );
            assert_eq!(app.state.appearance, AppearanceModeUi::Light);
            assert_eq!(
                app.actions.last(),
                Some(&PreferencesAction::SetAppearance(AppearanceModeUi::Light))
            );
            assert!(has_label_text(&ctx, "固定使用清爽浅色外观"));
            assert_eq!(
                find_node_value(&ctx, Role::Button, "外观主题：浅色").as_deref(),
                Some("已选中")
            );

            click_node(
                &mut ctx,
                &mut target,
                &mut app,
                Role::Button,
                "外观主题：深色",
            );
            assert_eq!(app.state.appearance, AppearanceModeUi::Dark);
            assert_eq!(
                app.actions.last(),
                Some(&PreferencesAction::SetAppearance(AppearanceModeUi::Dark))
            );
            assert!(has_label_text(&ctx, "固定使用深色护眼外观"));

            // Clicking the already active mode emits no duplicate action.
            let count_before = app.actions.len();
            click_node(
                &mut ctx,
                &mut target,
                &mut app,
                Role::Button,
                "外观主题：深色",
            );
            assert_eq!(app.actions.len(), count_before);

            click_node(
                &mut ctx,
                &mut target,
                &mut app,
                Role::Button,
                "外观主题：跟随系统",
            );
            assert_eq!(app.state.appearance, AppearanceModeUi::System);
            assert_eq!(
                app.actions.last(),
                Some(&PreferencesAction::SetAppearance(AppearanceModeUi::System))
            );
        }
    }

    #[test]
    fn offscreen_default_review_presets_and_disabled_toggle() {
        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(400.0, 900.0, 1.0).expect("offscreen init");
        let mut app =
            PreferencesHarness::new(PREFERENCES_PANEL_WIDTH, PreferencesPanelState::default());
        settle_frames(&mut ctx, &mut target, &mut app);

        assert_eq!(
            app.state.default_review_days,
            Some(DEFAULT_NEW_PROJECT_REVIEW_DAYS)
        );
        assert!(has_label_containing(&ctx, "仅作用于此后新建的项目"));

        for (label, expected) in [
            ("默认回顾周期：每 3 天", Some(3)),
            ("默认回顾周期：每 14 天", Some(14)),
            ("默认回顾周期：每 30 天", Some(30)),
            ("默认回顾周期：默认关闭", None),
            ("默认回顾周期：每 7 天", Some(7)),
        ] {
            click_node(&mut ctx, &mut target, &mut app, Role::Button, label);
            assert_eq!(app.state.default_review_days, expected);
            assert_eq!(
                app.actions.last(),
                Some(&PreferencesAction::SetDefaultReviewDays(expected))
            );
            assert_eq!(
                find_node_value(&ctx, Role::Button, label).as_deref(),
                Some("已选中")
            );
        }
    }

    #[test]
    fn offscreen_review_days_stepper_and_custom_input_boundary_validation() {
        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(400.0, 900.0, 1.0).expect("offscreen init");
        let mut app =
            PreferencesHarness::new(PREFERENCES_PANEL_WIDTH, PreferencesPanelState::default());
        settle_frames(&mut ctx, &mut target, &mut app);

        // 1. Stepper `-` from 7 -> 6, then `+` from 6 -> 7
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "减少默认回顾天数",
        );
        assert_eq!(app.state.default_review_days, Some(6));
        assert_eq!(
            app.actions.last(),
            Some(&PreferencesAction::SetDefaultReviewDays(Some(6)))
        );

        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "增加默认回顾天数",
        );
        assert_eq!(app.state.default_review_days, Some(7));

        // 2. Enter valid custom days "45" and click `应用`
        replace_text_input(
            &mut ctx,
            &mut target,
            &mut app,
            "自定义默认回顾天数",
            "45",
            false,
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "应用默认回顾天数",
        );
        assert_eq!(app.state.default_review_days, Some(45));
        assert_eq!(app.state.review_days_error, None);
        assert_eq!(
            app.actions.last(),
            Some(&PreferencesAction::SetDefaultReviewDays(Some(45)))
        );

        // 3. Enter out-of-range "366" and click `应用` -> inline Chinese error, no action emitted
        let count_before = app.actions.len();
        replace_text_input(
            &mut ctx,
            &mut target,
            &mut app,
            "自定义默认回顾天数",
            "366",
            false,
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "应用默认回顾天数",
        );
        assert_eq!(app.actions.len(), count_before);
        assert_eq!(app.state.default_review_days, Some(45));
        assert!(app.state.review_days_error.is_some());
        assert!(has_label_containing(&ctx, "1 至 365"));

        // 4. Enter lower boundary "1" via Enter -> clears error and disables `-` stepper
        replace_text_input(
            &mut ctx,
            &mut target,
            &mut app,
            "自定义默认回顾天数",
            "1",
            true,
        );
        assert_eq!(app.state.default_review_days, Some(1));
        assert_eq!(app.state.review_days_error, None);
        assert_eq!(
            find_node_value(&ctx, Role::Button, "减少默认回顾天数").as_deref(),
            Some("禁用")
        );

        // Clicking disabled `-` emits no action
        let count_at_min = app.actions.len();
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "减少默认回顾天数",
        );
        assert_eq!(app.actions.len(), count_at_min);

        // 5. Enter upper boundary "365" -> disables `+` stepper
        replace_text_input(
            &mut ctx,
            &mut target,
            &mut app,
            "自定义默认回顾天数",
            "365",
            true,
        );
        assert_eq!(app.state.default_review_days, Some(365));
        assert_eq!(
            find_node_value(&ctx, Role::Button, "增加默认回顾天数").as_deref(),
            Some("禁用")
        );
    }

    #[test]
    fn default_time_input_validation_sync_and_close_commit() {
        use fovea_core::domain::time::{DefaultTimes, ScheduleKind, TimeOfDay};

        use super::{PreferencesDateTimeAction, default_time_label, parse_default_time_input};

        assert_eq!(
            parse_default_time_input(" 9:05 ").unwrap().to_string(),
            "09:05"
        );
        assert_eq!(
            parse_default_time_input("17:00").unwrap().to_string(),
            "17:00"
        );
        for invalid in ["", "17", "24:00", "12:60", "5pm", "17:00:00", "明天"] {
            let err = parse_default_time_input(invalid).expect_err("invalid default time");
            assert!(err.contains("HH:MM"), "error for {invalid:?} was {err}");
        }
        assert_eq!(default_time_label(ScheduleKind::Defer), "推迟日期默认时刻");
        assert_eq!(
            default_time_label(ScheduleKind::Planned),
            "计划日期默认时刻"
        );
        assert_eq!(default_time_label(ScheduleKind::Due), "截止日期默认时刻");

        // A fresh panel shows the factory defaults; host sync replaces all three buffers.
        let mut state = PreferencesPanelState::default();
        assert_eq!(state.default_times, DefaultTimes::FACTORY);
        assert_eq!(state.default_time_inputs, ["00:00", "00:00", "17:00"]);
        let custom = DefaultTimes {
            defer: TimeOfDay::new(8, 0).unwrap(),
            planned: TimeOfDay::new(9, 30).unwrap(),
            due: TimeOfDay::new(18, 45).unwrap(),
        };
        state.sync_default_times(custom);
        assert_eq!(state.default_times, custom);
        assert_eq!(state.default_time_inputs, ["08:00", "09:30", "18:45"]);
        assert_eq!(
            PreferencesPanelState::default()
                .with_default_times(custom)
                .default_time_inputs,
            ["08:00", "09:30", "18:45"]
        );

        // Host sync never clobbers a buffer that is being edited.
        state.default_time_was_focused[2] = true;
        state.default_time_inputs[2] = "2".to_string();
        state.sync_default_times(DefaultTimes::FACTORY);
        assert_eq!(state.default_time_inputs, ["00:00", "00:00", "2"]);
        state.clear_focus_flags();
        assert_eq!(state.default_time_was_focused, [false; 3]);

        // Closing the panel commits valid drafts and reverts invalid ones to the saved value.
        state.default_time_inputs = [
            "7:30".to_string(),
            "not a time".to_string(),
            "21:15".to_string(),
        ];
        state.commit_default_time_inputs();
        assert_eq!(state.default_time_inputs, ["07:30", "00:00", "21:15"]);
        assert_eq!(state.default_time_errors, [None, None, None]);
        assert_eq!(
            state.take_date_time_actions(),
            vec![
                PreferencesDateTimeAction::SetDefaultTime {
                    kind: ScheduleKind::Defer,
                    time: TimeOfDay::new(7, 30).unwrap(),
                },
                PreferencesDateTimeAction::SetDefaultTime {
                    kind: ScheduleKind::Due,
                    time: TimeOfDay::new(21, 15).unwrap(),
                },
            ]
        );
        // Nothing changed since: committing again is a no-op.
        state.commit_default_time_inputs();
        assert!(state.take_date_time_actions().is_empty());
    }

    #[test]
    fn offscreen_default_times_section_commits_on_enter_and_blur_and_rejects_invalid_times() {
        use fovea_core::domain::time::{ScheduleKind, TimeOfDay};

        use super::PreferencesDateTimeAction;

        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(400.0, 1400.0, 1.0).expect("offscreen init");
        let mut app =
            PreferencesHarness::new(PREFERENCES_PANEL_WIDTH, PreferencesPanelState::default());
        settle_frames(&mut ctx, &mut target, &mut app);

        assert!(has_label_text(&ctx, "日期与时间"));
        for (label, value) in [
            ("推迟日期默认时刻", "00:00"),
            ("计划日期默认时刻", "00:00"),
            ("截止日期默认时刻", "17:00"),
        ] {
            assert_eq!(
                find_node_value(&ctx, Role::TextInput, label).as_deref(),
                Some(value),
                "default time input {label} should show its saved value"
            );
        }

        // 1. Enter commits a valid time and emits exactly one typed action.
        replace_text_input(
            &mut ctx,
            &mut target,
            &mut app,
            "截止日期默认时刻",
            "09:30",
            true,
        );
        assert_eq!(app.state.default_times.due.to_string(), "09:30");
        assert_eq!(
            app.state.take_date_time_actions(),
            vec![PreferencesDateTimeAction::SetDefaultTime {
                kind: ScheduleKind::Due,
                time: TimeOfDay::new(9, 30).unwrap(),
            }]
        );
        assert!(
            app.actions.is_empty(),
            "default times must not reuse PreferencesAction"
        );

        // 2. A single-digit hour is accepted and normalized to HH:MM.
        replace_text_input(
            &mut ctx,
            &mut target,
            &mut app,
            "推迟日期默认时刻",
            "8:05",
            true,
        );
        assert_eq!(app.state.default_time_inputs[0], "08:05");
        assert_eq!(
            app.state.take_date_time_actions(),
            vec![PreferencesDateTimeAction::SetDefaultTime {
                kind: ScheduleKind::Defer,
                time: TimeOfDay::new(8, 5).unwrap(),
            }]
        );

        // 3. An invalid time shows the inline error, keeps the draft, and emits nothing.
        replace_text_input(
            &mut ctx,
            &mut target,
            &mut app,
            "计划日期默认时刻",
            "25:00",
            true,
        );
        assert!(has_label_containing(&ctx, "默认时刻格式无效"));
        assert_eq!(app.state.default_time_inputs[1], "25:00");
        assert_eq!(app.state.default_times.planned.to_string(), "00:00");
        assert!(app.state.take_date_time_actions().is_empty());

        // 4. Typing a valid time and moving focus to another field commits on blur.
        replace_text_input(
            &mut ctx,
            &mut target,
            &mut app,
            "计划日期默认时刻",
            "10:15",
            false,
        );
        assert!(
            !has_label_containing(&ctx, "默认时刻格式无效"),
            "editing the field clears its previous error"
        );
        assert!(app.state.take_date_time_actions().is_empty());
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::TextInput,
            "截止日期默认时刻",
        );
        assert_eq!(app.state.default_times.planned.to_string(), "10:15");
        assert_eq!(
            app.state.take_date_time_actions(),
            vec![PreferencesDateTimeAction::SetDefaultTime {
                kind: ScheduleKind::Planned,
                time: TimeOfDay::new(10, 15).unwrap(),
            }]
        );

        // 5. Re-submitting the saved value emits no duplicate action.
        replace_text_input(
            &mut ctx,
            &mut target,
            &mut app,
            "截止日期默认时刻",
            "09:30",
            true,
        );
        assert!(app.state.take_date_time_actions().is_empty());
    }

    #[test]
    fn offscreen_global_hotkey_presets_disable_and_reset_default() {
        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(400.0, 900.0, 1.0).expect("offscreen init");
        let mut app =
            PreferencesHarness::new(PREFERENCES_PANEL_WIDTH, PreferencesPanelState::default());
        settle_frames(&mut ctx, &mut target, &mut app);

        assert!(has_label_text(&ctx, "已生效"));
        assert!(has_label_text(&ctx, "当前已生效：Ctrl+Alt+Space"));
        assert_eq!(
            find_node_value(&ctx, Role::Button, "恢复默认全局热键").as_deref(),
            Some("禁用")
        );

        for (label, expected) in [
            ("全局热键预设：Ctrl+Shift+Space", Some("Ctrl+Shift+Space")),
            ("全局热键预设：Alt+Shift+Space", Some("Alt+Shift+Space")),
            ("全局热键预设：Ctrl+Alt+N", Some("Ctrl+Alt+N")),
        ] {
            click_node(&mut ctx, &mut target, &mut app, Role::Button, label);
            assert_eq!(app.state.configured_hotkey.as_deref(), expected);
            assert_eq!(
                app.actions.last(),
                Some(&PreferencesAction::SetGlobalHotkey(
                    expected.map(str::to_string)
                ))
            );
        }

        // Disable hotkey via `停用`
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "全局热键预设：停用",
        );
        assert_eq!(app.state.configured_hotkey, None);
        assert_eq!(app.state.hotkey_status, GlobalHotkeyStatusUi::Disabled);
        assert_eq!(
            app.actions.last(),
            Some(&PreferencesAction::SetGlobalHotkey(None))
        );
        assert!(has_label_text(&ctx, "已停用"));

        // Click `恢复默认` -> emits ResetGlobalHotkeyDefault
        assert_eq!(
            find_node_value(&ctx, Role::Button, "恢复默认全局热键").as_deref(),
            Some("可用")
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "恢复默认全局热键",
        );
        assert_eq!(
            app.state.configured_hotkey.as_deref(),
            Some(DEFAULT_GLOBAL_HOTKEY_STR)
        );
        assert_eq!(app.state.hotkey_input, DEFAULT_GLOBAL_HOTKEY_STR);
        assert_eq!(
            app.actions.last(),
            Some(&PreferencesAction::ResetGlobalHotkeyDefault)
        );
    }

    #[test]
    fn offscreen_custom_hotkey_input_validates_and_normalizes() {
        let mut ctx = new_headless_context(Theme::dark());
        let mut target = Offscreen::new(400.0, 900.0, 1.0).expect("offscreen init");
        let mut app =
            PreferencesHarness::new(PREFERENCES_PANEL_WIDTH, PreferencesPanelState::default());
        settle_frames(&mut ctx, &mut target, &mut app);

        // 1. Valid custom chord (lowercase, reversed modifier order) -> normalized to `Ctrl+Alt+Q`
        replace_text_input(
            &mut ctx,
            &mut target,
            &mut app,
            "自定义全局热键输入框",
            "alt+ctrl+q",
            false,
        );
        click_node(&mut ctx, &mut target, &mut app, Role::Button, "应用热键");
        assert_eq!(app.state.hotkey_error, None);
        assert_eq!(app.state.hotkey_input, "Ctrl+Alt+Q");
        assert_eq!(app.state.configured_hotkey.as_deref(), Some("Ctrl+Alt+Q"));
        assert_eq!(
            app.actions.last(),
            Some(&PreferencesAction::SetGlobalHotkey(Some(
                "Ctrl+Alt+Q".to_string()
            )))
        );

        // 2. Invalid bare key without modifier ("Space") -> inline error, no action emitted
        let count_before = app.actions.len();
        replace_text_input(
            &mut ctx,
            &mut target,
            &mut app,
            "自定义全局热键输入框",
            "Space",
            false,
        );
        click_node(&mut ctx, &mut target, &mut app, Role::Button, "应用热键");
        assert_eq!(app.actions.len(), count_before);
        assert!(app.state.hotkey_error.is_some());
        assert!(has_label_containing(&ctx, "Ctrl、Alt 或 Win"));

        // 3. Invalid unknown key ("Ctrl+Alt+Mystery") -> inline error
        replace_text_input(
            &mut ctx,
            &mut target,
            &mut app,
            "自定义全局热键输入框",
            "Ctrl+Alt+Mystery",
            true,
        );
        assert_eq!(app.actions.len(), count_before);
        assert!(has_label_containing(&ctx, "无法识别的按键"));
    }

    #[test]
    fn offscreen_hotkey_conflict_banner_renders_and_supports_recovery() {
        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(400.0, 900.0, 1.0).expect("offscreen init");
        let conflict_msg =
            "全局快捷键 Ctrl+Alt+Space 已被其他程序占用，暂时无法从任意位置唤出快速入口。";
        let state = PreferencesPanelState::new(
            AppearanceModeUi::System,
            Some(7),
            Some("Ctrl+Alt+Space".to_string()),
            GlobalHotkeyStatusUi::Conflict(conflict_msg.to_string()),
        );
        let mut app = PreferencesHarness::new(PREFERENCES_PANEL_WIDTH, state);
        settle_frames(&mut ctx, &mut target, &mut app);

        assert!(has_label_text(&ctx, "被占用"));
        assert!(has_label_text(&ctx, "全局热键冲突或被其他程序占用"));
        assert!(has_label_text(&ctx, conflict_msg));

        // Even while configured_hotkey is already default, conflict state allows clicking `恢复默认`
        // to retry registration, or clicking another preset to switch away.
        assert_eq!(
            find_node_value(&ctx, Role::Button, "恢复默认全局热键").as_deref(),
            Some("可用")
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "全局热键预设：Ctrl+Shift+Space",
        );
        assert_eq!(
            app.actions.last(),
            Some(&PreferencesAction::SetGlobalHotkey(Some(
                "Ctrl+Shift+Space".to_string()
            )))
        );
    }

    #[test]
    fn offscreen_narrow_150_dpi_panel_has_no_overflow_or_button_overlap() {
        for width in [260.0_f32, 280.0_f32, 320.0_f32] {
            let mut ctx = new_headless_context(Theme::light());
            let mut target = Offscreen::new(width, 960.0, 1.5).expect("150% DPI offscreen init");
            let mut state = PreferencesPanelState::new(
                AppearanceModeUi::System,
                Some(7),
                Some("Ctrl+Alt+Space".to_string()),
                GlobalHotkeyStatusUi::Conflict(
                    "全局快捷键 Ctrl+Alt+Space 已被其他程序占用，请切换到备选组合键。".to_string(),
                ),
            );
            state.review_days_error = Some("默认回顾天数需在 1 至 365 天之间。".to_string());
            state.hotkey_error = Some("全局热键必须包含修饰键与合法主键。".to_string());
            let mut app = PreferencesHarness::new(width, state);
            settle_frames(&mut ctx, &mut target, &mut app);

            let tree = ctx.accessibility();
            let mut layout_nodes: Vec<(Role, String, AccessRect)> = Vec::new();
            let max_x = f64::from(width) + 0.5;

            for (_, node) in &tree.nodes {
                let role = node.role();
                if !matches!(role, Role::Button | Role::TextInput | Role::Label) {
                    continue;
                }
                let Some(bounds) = node.bounds() else {
                    continue;
                };
                assert!(
                    bounds.x0 >= -0.5 && bounds.x1 <= max_x,
                    "width={width} (150% DPI): node ({role:?}, label={:?}, value={:?}) \
                     overflowed horizontal bounds [0, {max_x}]: x0={}, x1={}",
                    node.label(),
                    node.value(),
                    bounds.x0,
                    bounds.x1
                );
                assert!(
                    bounds.x1 > bounds.x0 && bounds.y1 > bounds.y0,
                    "width={width}: node ({role:?}, {:?}) must have positive geometry: {bounds:?}",
                    node.label()
                );
                let name = node
                    .label()
                    .or_else(|| node.value())
                    .unwrap_or("<unlabeled>")
                    .to_string();
                layout_nodes.push((role, name, bounds));
            }

            // Ensure no two rendered labels or interactive controls overlap each other.
            for i in 0..layout_nodes.len() {
                for j in (i + 1)..layout_nodes.len() {
                    let (role_a, name_a, a) = &layout_nodes[i];
                    let (role_b, name_b, b) = &layout_nodes[j];
                    let x_overlap = a.x0 < b.x1 - 0.5 && b.x0 < a.x1 - 0.5;
                    let y_overlap = a.y0 < b.y1 - 0.5 && b.y0 < a.y1 - 0.5;
                    assert!(
                        !(x_overlap && y_overlap),
                        "width={width} (150% DPI): ({role_a:?}, '{name_a}') ({a:?}) and \
                         ({role_b:?}, '{name_b}') ({b:?}) must not overlap"
                    );
                }
            }
        }
    }

    #[test]
    fn offscreen_accessibility_roles_and_labels_are_complete() {
        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(400.0, 900.0, 1.0).expect("offscreen init");
        let mut app =
            PreferencesHarness::new(PREFERENCES_PANEL_WIDTH, PreferencesPanelState::default());
        settle_frames(&mut ctx, &mut target, &mut app);

        let required_buttons = [
            "外观主题：跟随系统",
            "外观主题：浅色",
            "外观主题：深色",
            "默认回顾周期：每 3 天",
            "默认回顾周期：每 7 天",
            "默认回顾周期：每 14 天",
            "默认回顾周期：每 30 天",
            "默认回顾周期：默认关闭",
            "减少默认回顾天数",
            "增加默认回顾天数",
            "应用默认回顾天数",
            "全局热键预设：Ctrl+Alt+Space（默认）",
            "全局热键预设：Ctrl+Shift+Space",
            "全局热键预设：Alt+Shift+Space",
            "全局热键预设：Ctrl+Alt+N",
            "全局热键预设：停用",
            "应用热键",
            "恢复默认全局热键",
        ];
        for label in required_buttons {
            assert!(
                find_node_bounds(&ctx, Role::Button, label).is_some(),
                "expected accessible Button '{label}' to be present"
            );
        }

        let required_inputs = ["自定义默认回顾天数", "自定义全局热键输入框"];
        for label in required_inputs {
            assert!(
                find_node_bounds(&ctx, Role::TextInput, label).is_some(),
                "expected accessible TextInput '{label}' to be present"
            );
        }

        // Verify no button in the panel is unlabeled.
        let tree = ctx.accessibility();
        for (_, node) in &tree.nodes {
            if node.role() == Role::Button {
                assert!(
                    node.label().is_some_and(|l| !l.trim().is_empty()),
                    "every Button must have a non-empty aria_label"
                );
            }
        }
    }

    #[test]
    fn offscreen_stepping_from_disabled_review_restores_default_interval() {
        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(400.0, 900.0, 1.0).expect("offscreen init");
        let state = PreferencesPanelState::new(
            AppearanceModeUi::System,
            None,
            Some(DEFAULT_GLOBAL_HOTKEY_STR.to_string()),
            GlobalHotkeyStatusUi::default(),
        );
        let mut app = PreferencesHarness::new(PREFERENCES_PANEL_WIDTH, state);
        settle_frames(&mut ctx, &mut target, &mut app);

        assert_eq!(
            find_node_value(&ctx, Role::Button, "减少默认回顾天数").as_deref(),
            Some("禁用")
        );
        assert_eq!(
            find_node_value(&ctx, Role::Button, "增加默认回顾天数").as_deref(),
            Some("可用")
        );

        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "增加默认回顾天数",
        );
        assert_eq!(
            app.state.default_review_days,
            Some(DEFAULT_NEW_PROJECT_REVIEW_DAYS)
        );
        assert_eq!(
            app.actions.last(),
            Some(&PreferencesAction::SetDefaultReviewDays(Some(
                DEFAULT_NEW_PROJECT_REVIEW_DAYS
            )))
        );
    }

    #[test]
    fn opt28_preferences_offscreen_reminders_card_toggles_and_actions() {
        use fovea_core::{
            GlobalReminderPrefs, REMINDER_LEAD_1D, REMINDER_LEAD_1H, REMINDER_LEAD_15M,
        };

        use super::PreferencesReminderAction;

        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(400.0, 1020.0, 1.0).expect("offscreen init");
        let state = PreferencesPanelState::default().with_reminder_prefs(GlobalReminderPrefs {
            enabled: true,
            before_due_minutes: vec![REMINDER_LEAD_15M],
            notify_at_due: true,
            notify_on_defer: false,
            notify_on_planned: false,
        });
        let mut app = PreferencesHarness::new(PREFERENCES_PANEL_WIDTH, state);
        settle_frames(&mut ctx, &mut target, &mut app);

        assert!(has_label_text(&ctx, "通知与提醒"));

        // Toggle +1h, +1d, defer arrival, planned arrival.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "默认提醒：提前 1 小时",
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "默认提醒：提前 1 天",
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "默认提醒：推迟到达",
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "默认提醒：计划到达",
        );

        let emitted = app.state.take_reminder_actions();
        assert_eq!(emitted.len(), 4);
        assert_eq!(
            emitted.last(),
            Some(&PreferencesReminderAction::SetGlobalReminderPrefs(
                GlobalReminderPrefs {
                    enabled: true,
                    before_due_minutes: vec![REMINDER_LEAD_15M, REMINDER_LEAD_1H, REMINDER_LEAD_1D],
                    notify_at_due: true,
                    notify_on_defer: true,
                    notify_on_planned: true,
                }
            ))
        );

        // Toggle master switch off -> hides individual trigger pills and persists enabled=false.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "全局本地提醒开关",
        );
        assert!(!app.state.reminder_prefs.enabled);
        let master_actions = app.state.take_reminder_actions();
        assert!(matches!(
            master_actions.last(),
            Some(PreferencesReminderAction::SetGlobalReminderPrefs(p)) if !p.enabled
        ));
    }

    #[test]
    fn opt28_preferences_offscreen_150_dpi_light_dark_and_30_frame_steady_state() {
        for theme in [Theme::light(), Theme::dark()] {
            let mut ctx = new_headless_context(theme);
            let mut target = Offscreen::new(400.0, 1080.0, 1.5).expect("150% DPI offscreen");
            let mut app =
                PreferencesHarness::new(PREFERENCES_PANEL_WIDTH, PreferencesPanelState::default());
            for _ in 0..8 {
                let out = ctx.frame(&mut target, &mut app);
                assert!(out.drawn);
                if !out.repaint {
                    break;
                }
            }
            for frame_idx in 0..30 {
                let out = ctx.frame(&mut target, &mut app);
                assert!(out.drawn);
                assert!(
                    !out.repaint,
                    "frame #{frame_idx}: Preferences panel with 通知与提醒 at 150% DPI must settle"
                );
            }
        }
    }
}
