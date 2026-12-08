//! Structured outline clipboard I/O, paste-detection heuristics, and the centered
//! 「批量导入大纲清单（Markdown / TaskPaper）」 modal (`OPT-21`).
//!
//! Responsibilities:
//! 1. **Win32 Unicode clipboard safe read/write** (`#[cfg(windows)]`): pure Rust FFI over
//!    `CF_UNICODETEXT` (`user32` / `kernel32`, zero external crate dependencies) with RAII
//!    clipboard & `GlobalLock` guards plus an injectable [`ClipboardProvider`] / [`MockClipboard`]
//!    abstraction for deterministic testing.
//! 2. **Paste heuristic** ([`looks_like_structured_outline_paste`]): distinguishes structured
//!    multi-line outlines, Markdown checklists (`- [ ]`), and TaskPaper `@due`/`@tags` metadata
//!    from ordinary single-line text pastes so normal editing never triggers bulk tree creation.
//! 3. **Lightweight centered import modal** ([`OutlineImportModalState`] +
//!    [`render_outline_import_modal`]): supports one-click clipboard fill or direct multiline
//!    editing, live parsed summary preview (`"已识别：1 个项目 · 8 条动作（含 3 条子动作、2 个标签）"`),
//!    `Ctrl+Enter` / `[导入]` submission, `Esc` / backdrop dismissal, Light/Dark `Palette`
//!    fidelity, 150% DPI viewport clamping, and **30 consecutive resting frames with
//!    `repaint == false`**.

use chrono::NaiveDateTime;
use cpui::{Color, IconName, Input, Key, KeyCode, Place, Rect, Ui};
use fovea_core::domain::outline_text::{
    OutlineExportFormat, OutlineSummaryStats, ParsedOutlineDocument, export_project_to_outline,
    export_tasks_to_outline, parse_structured_outline_with_defaults,
};
use fovea_core::storage::OutlineImportTarget;
use fovea_core::{DefaultTimes, Project, TaskItemView};

use crate::theme::{COLOR_INBOX, COLOR_PROJECTS, Palette};
use crate::widgets::outline_icon_button;

// ---------------------------------------------------------------------------
// 1. Constants
// ---------------------------------------------------------------------------

/// Maximum logical width of the centered Outline Import modal card.
pub const OUTLINE_IMPORT_MAX_CARD_WIDTH: f32 = 620.0;

/// Minimum logical viewport margin kept around the centered Outline Import card.
pub const OUTLINE_IMPORT_VIEWPORT_MARGIN: f32 = 12.0;

/// Placeholder prompt rendered inside the multiline outline import `Textarea`.
pub const OUTLINE_IMPORT_PLACEHOLDER: &str = "\
粘贴或输入 Markdown 清单 / OmniFocus TaskPaper 大纲，例如：\n\
项目名称: @parallel(false) @autodone(true)\n\
\t- 准备汇报 @due(周五 18:00) @planned(明天) @estimate(30m) @tags(工作) @flagged\n\
\t\t- 收集各部门数据";

// ---------------------------------------------------------------------------
// 2. Clipboard Provider & Safe Win32 Unicode Clipboard FFI
// ---------------------------------------------------------------------------

/// Abstraction over plain-text clipboard read/write so desktop callers use [`SystemClipboard`]
/// while tests inject [`MockClipboard`] without touching the user's real OS clipboard.
pub trait ClipboardProvider {
    /// Reads plain Unicode text from the clipboard (`Ok(None)` when empty or non-text).
    fn read_text(&self) -> Result<Option<String>, String>;
    /// Replaces the clipboard contents with `text`.
    fn write_text(&mut self, text: &str) -> Result<(), String>;
}

/// Real OS clipboard backend using pure Win32 `CF_UNICODETEXT` FFI on Windows.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClipboard;

impl ClipboardProvider for SystemClipboard {
    fn read_text(&self) -> Result<Option<String>, String> {
        read_system_clipboard_text()
    }

    fn write_text(&mut self, text: &str) -> Result<(), String> {
        write_system_clipboard_text(text)
    }
}

/// Deterministic in-memory clipboard implementation for unit and headless UI tests.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MockClipboard {
    content: Option<String>,
}

impl MockClipboard {
    /// Creates an empty [`MockClipboard`].
    pub const fn empty() -> Self {
        Self { content: None }
    }

    /// Creates a [`MockClipboard`] pre-populated with `text`.
    pub fn with_text(text: impl Into<String>) -> Self {
        Self {
            content: Some(text.into()),
        }
    }

    /// Borrows the currently stored text slice, if any.
    pub fn as_str(&self) -> Option<&str> {
        self.content.as_deref()
    }
}

impl ClipboardProvider for MockClipboard {
    fn read_text(&self) -> Result<Option<String>, String> {
        Ok(self.content.clone())
    }

    fn write_text(&mut self, text: &str) -> Result<(), String> {
        self.content = Some(text.to_string());
        Ok(())
    }
}

/// Formats `tasks` in `format` and writes the resulting structured outline text to `clipboard`.
pub fn copy_tasks_outline_to_clipboard(
    clipboard: &mut dyn ClipboardProvider,
    tasks: &[TaskItemView],
    format: OutlineExportFormat,
) -> Result<String, String> {
    let text = export_tasks_to_outline(tasks, format);
    clipboard.write_text(&text)?;
    Ok(text)
}

/// Formats `project` and its `tasks` in `format` and writes the resulting structured outline text
/// to `clipboard`.
pub fn copy_project_outline_to_clipboard(
    clipboard: &mut dyn ClipboardProvider,
    project: &Project,
    tasks: &[TaskItemView],
    format: OutlineExportFormat,
) -> Result<String, String> {
    let text = export_project_to_outline(project, tasks, format);
    clipboard.write_text(&text)?;
    Ok(text)
}

/// Encodes UTF-8 text into NUL-terminated UTF-16LE units with Windows CRLF (`\r\n`) line endings
/// suitable for `CF_UNICODETEXT`.
pub(crate) fn encode_win32_unicode_clipboard(text: &str) -> Vec<u16> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let crlf = normalized.replace('\n', "\r\n");
    let mut wide: Vec<u16> = crlf.encode_utf16().collect();
    wide.push(0);
    wide
}

/// Decodes a bounded UTF-16 slice (stopping at the first NUL unit if present) into UTF-8 with
/// canonical `\n` line endings.
pub(crate) fn decode_win32_unicode_clipboard(raw_units: &[u16]) -> String {
    let nul_pos = raw_units
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(raw_units.len());
    let decoded = String::from_utf16_lossy(&raw_units[..nul_pos]);
    decoded.replace("\r\n", "\n").replace('\r', "\n")
}

/// Reads plain Unicode text (`CF_UNICODETEXT`) from the Windows system clipboard.
#[cfg(windows)]
pub fn read_system_clipboard_text() -> Result<Option<String>, String> {
    win32_clipboard::read_unicode_text()
}

/// Writes plain Unicode text (`CF_UNICODETEXT`) to the Windows system clipboard.
#[cfg(windows)]
pub fn write_system_clipboard_text(text: &str) -> Result<(), String> {
    win32_clipboard::write_unicode_text(text)
}

#[cfg(not(windows))]
pub fn read_system_clipboard_text() -> Result<Option<String>, String> {
    Err("当前平台暂不支持原生剪贴板读取".to_string())
}

#[cfg(not(windows))]
pub fn write_system_clipboard_text(_text: &str) -> Result<(), String> {
    Err("当前平台暂不支持原生剪贴板写入".to_string())
}

#[cfg(windows)]
mod win32_clipboard {
    use std::ffi::c_void;
    use std::ptr::{self, null_mut};
    use std::thread;
    use std::time::Duration;

    use super::{decode_win32_unicode_clipboard, encode_win32_unicode_clipboard};

    type Bool = i32;
    type Handle = *mut c_void;
    type Hwnd = *mut c_void;

    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x0002;
    const OPEN_RETRY_COUNT: usize = 5;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(h_wnd_new_owner: Hwnd) -> Bool;
        fn CloseClipboard() -> Bool;
        fn EmptyClipboard() -> Bool;
        fn IsClipboardFormatAvailable(format: u32) -> Bool;
        fn GetClipboardData(u_format: u32) -> Handle;
        fn SetClipboardData(u_format: u32, h_mem: Handle) -> Handle;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> Handle;
        fn GlobalFree(h_mem: Handle) -> Handle;
        fn GlobalLock(h_mem: Handle) -> *const c_void;
        fn GlobalUnlock(h_mem: Handle) -> Bool;
        fn GlobalSize(h_mem: Handle) -> usize;
    }

    struct ClipboardGuard;

    impl ClipboardGuard {
        fn open() -> Result<Self, String> {
            for attempt in 0..OPEN_RETRY_COUNT {
                // SAFETY: `OpenClipboard(NULL)` associates the open clipboard with the current
                // task and returns non-zero on success.
                let opened = unsafe { OpenClipboard(null_mut()) };
                if opened != 0 {
                    return Ok(Self);
                }
                if attempt + 1 < OPEN_RETRY_COUNT {
                    thread::sleep(Duration::from_millis(4));
                }
            }
            Err("无法打开系统剪贴板（可能正被其他应用占用）".to_string())
        }
    }

    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            // SAFETY: `ClipboardGuard` is only constructed after a successful `OpenClipboard`.
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    struct GlobalLockGuard {
        handle: Handle,
        ptr: *const c_void,
    }

    impl GlobalLockGuard {
        fn lock(handle: Handle) -> Result<Self, String> {
            // SAFETY: `handle` is a valid non-null `HGLOBAL` returned by `GlobalAlloc` or
            // `GetClipboardData`.
            let ptr = unsafe { GlobalLock(handle) };
            if ptr.is_null() {
                return Err("锁定剪贴板全局内存失败".to_string());
            }
            Ok(Self { handle, ptr })
        }
    }

    impl Drop for GlobalLockGuard {
        fn drop(&mut self) {
            // SAFETY: `self.handle` was successfully locked by `GlobalLock`.
            unsafe {
                let _ = GlobalUnlock(self.handle);
            }
        }
    }

    pub(super) fn read_unicode_text() -> Result<Option<String>, String> {
        let _guard = ClipboardGuard::open()?;
        // SAFETY: Clipboard is open and guarded by `_guard`.
        if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } == 0 {
            return Ok(None);
        }
        // SAFETY: Clipboard is open; `GetClipboardData` returns a system-owned `HGLOBAL` valid
        // until `CloseClipboard`.
        let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
        if handle.is_null() {
            return Ok(None);
        }
        // SAFETY: `handle` is non-null and valid while clipboard remains open.
        let byte_size = unsafe { GlobalSize(handle) };
        let max_units = byte_size / std::mem::size_of::<u16>();
        if max_units == 0 {
            return Ok(Some(String::new()));
        }

        let locked = GlobalLockGuard::lock(handle)?;
        // SAFETY: `locked.ptr` points to at least `max_units * 2` readable bytes owned by the
        // locked clipboard `HGLOBAL`; `u16` alignment is guaranteed by `GlobalAlloc` (8+ bytes).
        let units = unsafe { std::slice::from_raw_parts(locked.ptr.cast::<u16>(), max_units) };
        Ok(Some(decode_win32_unicode_clipboard(units)))
    }

    pub(super) fn write_unicode_text(text: &str) -> Result<(), String> {
        let wide = encode_win32_unicode_clipboard(text);
        let byte_len = wide
            .len()
            .checked_mul(std::mem::size_of::<u16>())
            .ok_or_else(|| "剪贴板文本过大".to_string())?;

        let _guard = ClipboardGuard::open()?;
        // SAFETY: Clipboard is open and guarded by `_guard`.
        if unsafe { EmptyClipboard() } == 0 {
            return Err("清空系统剪贴板失败".to_string());
        }

        // SAFETY: Allocating `GMEM_MOVEABLE` buffer for `SetClipboardData`.
        let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) };
        if handle.is_null() {
            return Err("分配剪贴板全局内存失败".to_string());
        }

        {
            let locked = match GlobalLockGuard::lock(handle) {
                Ok(l) => l,
                Err(err) => {
                    // SAFETY: Ownership was not transferred to the OS yet, so free `handle`.
                    unsafe {
                        let _ = GlobalFree(handle);
                    }
                    return Err(err);
                }
            };
            // SAFETY: `locked.ptr` points to our freshly `GlobalAlloc`'d writable buffer of
            // `byte_len == wide.len() * 2` bytes and does not overlap `wide`.
            unsafe {
                ptr::copy_nonoverlapping(
                    wide.as_ptr(),
                    locked.ptr.cast_mut().cast::<u16>(),
                    wide.len(),
                );
            }
        }

        // SAFETY: `handle` is unlocked and ready for ownership transfer to Windows clipboard.
        let result = unsafe { SetClipboardData(CF_UNICODETEXT, handle) };
        if result.is_null() {
            // SAFETY: Transfer failed; caller retains ownership and must free `handle`.
            unsafe {
                let _ = GlobalFree(handle);
            }
            return Err("写入系统剪贴板失败".to_string());
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 3. Structured Outline Paste Heuristic
// ---------------------------------------------------------------------------

/// Known TaskPaper / Fovea inline metadata directive prefixes recognized by
/// [`looks_like_structured_outline_paste`].
const STRUCTURED_DIRECTIVES: &[&str] = &[
    "@due(",
    "@defer(",
    "@planned(",
    "@tags(",
    "@tag(",
    "@context(",
    "@estimate(",
    "@est(",
    "@flagged",
    "@parallel(",
    "@autodone(",
    "@done",
    "@dropped",
];

/// Returns `true` when `text` looks like a structured multi-line checklist or a line carrying
/// Markdown checklist (`- [ ]`, `* [x]`, `1. [ ]`) or TaskPaper metadata (`@due(...)`,
/// `@tags(...)`, `@flagged`, etc.).
///
/// Ordinary single-line plain text (e.g. `"买咖啡豆"`, `"修复登录 bug"`) returns `false` so
/// regular title pasting never unexpectedly triggers batch outline tree creation.
pub fn looks_like_structured_outline_paste(text: &str) -> bool {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let non_empty_lines: Vec<&str> = normalized
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();

    if non_empty_lines.is_empty() {
        return false;
    }

    if non_empty_lines.len() >= 2 {
        return true;
    }

    let trimmed = non_empty_lines[0].trim();
    has_markdown_checkbox_prefix(trimmed) || has_known_taskpaper_directive(trimmed)
}

fn has_markdown_checkbox_prefix(trimmed: &str) -> bool {
    let after_bullet = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
        .or_else(|| {
            let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 || digits > 6 {
                return None;
            }
            let rest = &trimmed[digits..];
            rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") "))
        });
    let Some(rest) = after_bullet.map(str::trim_start) else {
        return false;
    };
    let bytes = rest.as_bytes();
    bytes.len() >= 3
        && bytes[0] == b'['
        && matches!(bytes[1], b' ' | b'x' | b'X' | b'-' | b'~')
        && bytes[2] == b']'
        && (bytes.len() == 3 || bytes[3] == b' ' || bytes[3] == b'\t')
}

fn has_known_taskpaper_directive(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    for directive in STRUCTURED_DIRECTIVES {
        for (idx, _) in lower.match_indices(directive) {
            let preceded_by_boundary = idx == 0
                || lower[..idx]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace);
            if !preceded_by_boundary {
                continue;
            }
            if directive.ends_with('(') {
                return true;
            }
            let end = idx + directive.len();
            let followed_by_boundary = end == lower.len()
                || lower[end..]
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_whitespace() || ch == '(');
            if followed_by_boundary {
                return true;
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// 4. Live Preview Summary Formatter & Modal State Machine
// ---------------------------------------------------------------------------

/// Formats parsed outline counts into a concise Simplified Chinese preview summary string
/// (e.g. `"已识别：1 个项目 · 8 条动作（含 3 条子动作、2 个标签）"`).
pub fn format_outline_preview_summary(stats: &OutlineSummaryStats) -> String {
    if stats.project_count == 0 && stats.total_task_count == 0 {
        return "暂未识别到可导入的大纲条目，请粘贴 Markdown 清单或 TaskPaper 文本".to_string();
    }

    let mut primary = Vec::with_capacity(2);
    if stats.project_count > 0 {
        primary.push(format!("{} 个项目", stats.project_count));
    }
    if stats.total_task_count > 0 {
        primary.push(format!("{} 条动作", stats.total_task_count));
    }

    let mut details = Vec::with_capacity(2);
    if stats.subtask_count > 0 {
        details.push(format!("{} 条子动作", stats.subtask_count));
    }
    if stats.unique_tag_count > 0 {
        details.push(format!("{} 个标签", stats.unique_tag_count));
    }

    if details.is_empty() {
        format!("已识别：{}", primary.join(" · "))
    } else {
        format!(
            "已识别：{}（含 {}）",
            primary.join(" · "),
            details.join("、")
        )
    }
}

/// Semantic action emitted by [`render_outline_import_modal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutlineImportModalAction {
    /// User confirmed batch import (`[导入]` button or `Ctrl+Enter` / `Cmd+Enter`).
    Import {
        document: ParsedOutlineDocument,
        target: OutlineImportTarget,
    },
    /// User cancelled (`Esc`, `[取消]`, close icon, or dimmed backdrop click).
    Close,
}

/// Read-only per-frame context passed to [`render_outline_import_modal`].
#[derive(Debug, Clone, Copy)]
pub struct OutlineImportRenderContext<'a> {
    /// Current local wall-clock timestamp used to evaluate natural-language `@due(...)` /
    /// `@defer(...)` / `@planned(...)` expressions.
    pub now_local: NaiveDateTime,
    /// Optional injected clipboard text for deterministic tests; when `None`, clicking
    /// `[从剪贴板填入]` reads from the OS clipboard via [`read_system_clipboard_text`].
    pub clipboard_override: Option<&'a str>,
}

impl<'a> OutlineImportRenderContext<'a> {
    /// Constructs a render context backed by the real OS clipboard.
    pub const fn new(now_local: NaiveDateTime) -> Self {
        Self {
            now_local,
            clipboard_override: None,
        }
    }

    /// Constructs a render context with deterministic injected clipboard text for tests.
    pub const fn with_mock_clipboard(now_local: NaiveDateTime, clipboard_text: &'a str) -> Self {
        Self {
            now_local,
            clipboard_override: Some(clipboard_text),
        }
    }
}

/// Self-contained state machine for Fovea's centered「批量导入大纲清单」modal (`OPT-21`).
#[derive(Debug, Clone)]
pub struct OutlineImportModalState {
    /// Whether the modal overlay is currently visible.
    pub is_open: bool,
    /// Multiline outline text draft editable inside the modal's `Textarea`.
    pub draft_text: String,
    /// Resolved import destination (`Inbox`, `Project`, or `CreateProjects`).
    pub target: OutlineImportTarget,
    /// Human-readable Simplified Chinese destination label (e.g. `"收件箱"`, `"项目：研发冲刺"`).
    pub target_label: String,
    /// Optional transient notice shown beside the live summary (e.g. clipboard error or filled hint).
    pub status_hint: Option<String>,
    /// Requests automatic keyboard focus on the multiline `Textarea` on the next frame.
    pub focus_textarea_requested: bool,
    just_opened: bool,
    backdrop_pressed: bool,
    card_rect: Rect,
    textarea_was_focused: bool,
    // Default times added to date-only `@due(...)` / `@defer(...)` / `@planned(...)` directives.
    default_times: DefaultTimes,
    // Cached parse result keyed by `(draft_text, now_local)` to avoid redundant idle-frame work.
    cache_valid: bool,
    cached_text: String,
    cached_now: Option<NaiveDateTime>,
    cached_doc: ParsedOutlineDocument,
    cached_stats: OutlineSummaryStats,
}

impl Default for OutlineImportModalState {
    fn default() -> Self {
        Self::new()
    }
}

impl OutlineImportModalState {
    /// Creates a closed [`OutlineImportModalState`] targeting Inbox by default.
    pub fn new() -> Self {
        Self {
            is_open: false,
            draft_text: String::new(),
            target: OutlineImportTarget::Inbox,
            target_label: "收件箱".to_string(),
            status_hint: None,
            focus_textarea_requested: false,
            just_opened: false,
            backdrop_pressed: false,
            card_rect: Rect::default(),
            textarea_was_focused: false,
            default_times: DefaultTimes::FACTORY,
            cache_valid: false,
            cached_text: String::new(),
            cached_now: None,
            cached_doc: ParsedOutlineDocument::default(),
            cached_stats: OutlineSummaryStats::default(),
        }
    }

    /// Sets the default times that date-only `@due(...)` / `@defer(...)` / `@planned(...)`
    /// directives receive when the draft is parsed, re-parsing the draft if they changed.
    pub fn set_default_times(&mut self, default_times: DefaultTimes) {
        if self.default_times != default_times {
            self.default_times = default_times;
            self.cache_valid = false;
        }
    }

    /// Opens the modal with `target`, human-readable `target_label`, and optional initial outline
    /// `initial_text` (e.g. pre-filled from the system clipboard).
    pub fn open(
        &mut self,
        target: OutlineImportTarget,
        target_label: impl Into<String>,
        initial_text: Option<String>,
    ) {
        self.is_open = true;
        self.target = target;
        self.target_label = target_label.into();
        self.draft_text = initial_text.unwrap_or_default();
        self.status_hint = None;
        self.focus_textarea_requested = true;
        self.just_opened = true;
        self.backdrop_pressed = false;
        self.card_rect = Rect::default();
        self.cache_valid = false;
    }

    /// Closes the modal and clears transient draft, hint, and overlay state.
    pub fn close(&mut self) {
        self.is_open = false;
        self.draft_text.clear();
        self.status_hint = None;
        self.focus_textarea_requested = false;
        self.just_opened = false;
        self.backdrop_pressed = false;
        self.card_rect = Rect::default();
        self.textarea_was_focused = false;
        self.cache_valid = false;
        self.cached_text.clear();
        self.cached_now = None;
        self.cached_doc = ParsedOutlineDocument::default();
        self.cached_stats = OutlineSummaryStats::default();
    }

    /// Reads text from `clipboard` into [`Self::draft_text`], updating [`Self::status_hint`].
    /// Returns `true` if non-empty clipboard text was filled.
    pub fn fill_from_clipboard(&mut self, clipboard: &dyn ClipboardProvider) -> bool {
        match clipboard.read_text() {
            Ok(Some(text)) if !text.trim().is_empty() => {
                self.draft_text = text;
                self.cache_valid = false;
                self.status_hint = Some("已从剪贴板填入大纲文本".to_string());
                true
            }
            Ok(_) => {
                self.status_hint = Some("剪贴板中没有可用的纯文本内容".to_string());
                false
            }
            Err(err) => {
                self.status_hint = Some(err);
                false
            }
        }
    }

    /// Re-parses [`Self::draft_text`] only when the draft or `now_local` changed since the last
    /// evaluation, returning the cached [`ParsedOutlineDocument`] and [`OutlineSummaryStats`].
    pub fn ensure_parsed(
        &mut self,
        now_local: NaiveDateTime,
    ) -> (&ParsedOutlineDocument, OutlineSummaryStats) {
        let needs_parse = !self.cache_valid
            || self.cached_now != Some(now_local)
            || self.cached_text != self.draft_text;
        if needs_parse {
            let doc = parse_structured_outline_with_defaults(
                &self.draft_text,
                now_local,
                self.default_times,
            );
            let stats = doc.stats();
            self.cached_text.clone_from(&self.draft_text);
            self.cached_now = Some(now_local);
            self.cached_doc = doc;
            self.cached_stats = stats;
            self.cache_valid = true;
        }
        (&self.cached_doc, self.cached_stats)
    }

    /// Returns the live preview summary text for the current draft evaluated at `now_local`.
    pub fn preview_summary(&mut self, now_local: NaiveDateTime) -> String {
        let (_, stats) = self.ensure_parsed(now_local);
        format_outline_preview_summary(&stats)
    }

    /// Returns `true` when the modal's `Textarea` held keyboard focus on the most recent frame.
    pub const fn is_textarea_focused(&self) -> bool {
        self.textarea_was_focused
    }

    /// Returns the most recently measured logical bounding rectangle of the centered modal card.
    pub const fn card_rect(&self) -> Rect {
        self.card_rect
    }
}

// ---------------------------------------------------------------------------
// 5. Centered Modal Renderer (`render_outline_import_modal`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct ModalCardGeometry {
    x: f32,
    y: f32,
    width: f32,
    max_height: f32,
    textarea_rows: u32,
}

fn compute_modal_geometry(win_w: f32, win_h: f32) -> ModalCardGeometry {
    let margin = OUTLINE_IMPORT_VIEWPORT_MARGIN;
    let safe_w = win_w.max(320.0);
    let safe_h = win_h.max(260.0);

    let max_card_w = (safe_w - margin * 2.0).max(280.0);
    let width = (safe_w - 64.0)
        .clamp(360.0, OUTLINE_IMPORT_MAX_CARD_WIDTH)
        .min(max_card_w);
    let x = ((safe_w - width) * 0.5).round().max(margin);

    let max_height = (safe_h - margin * 2.0).max(220.0);
    let textarea_rows = if max_height >= 480.0 {
        9
    } else if max_height >= 390.0 {
        7
    } else {
        5
    };
    let estimated_h = (224.0 + (textarea_rows as f32) * 20.0).min(max_height);
    let preferred_y = ((safe_h - estimated_h) * 0.36).clamp(margin, 112.0);
    let max_y = (safe_h - margin - estimated_h).max(margin);
    let y = preferred_y.min(max_y).round();

    ModalCardGeometry {
        x,
        y,
        width,
        max_height,
        textarea_rows,
    }
}

/// Renders the centered「批量导入大纲清单（Markdown / TaskPaper）」modal, deriving Fovea's
/// [`Palette`] from the active CPUI [`cpui::Theme`].
///
/// Returns `None` immediately without declaring any nodes when `!state.is_open`.
pub fn render_outline_import_modal(
    ui: &mut Ui<'_>,
    state: &mut OutlineImportModalState,
    ctx: &OutlineImportRenderContext<'_>,
) -> Option<OutlineImportModalAction> {
    if !state.is_open {
        return None;
    }
    let palette = Palette::from_theme(&ui.theme());
    render_outline_import_modal_with_palette(ui, &palette, state, ctx)
}

/// Renders the centered「批量导入大纲清单」modal reusing an already-resolved [`Palette`].
pub fn render_outline_import_modal_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut OutlineImportModalState,
    ctx: &OutlineImportRenderContext<'_>,
) -> Option<OutlineImportModalAction> {
    if !state.is_open {
        return None;
    }

    let (win_w, win_h) = ui.window_size();
    let geom = compute_modal_geometry(win_w, win_h);

    let scrim = if palette.is_dark {
        Color::hex(0x000000).alpha(0.56)
    } else {
        Color::hex(0x0F172A).alpha(0.28)
    };
    let shadow_color = Color::hex(0x000000).alpha(if palette.is_dark { 0.58 } else { 0.22 });
    let accent = match state.target {
        OutlineImportTarget::Inbox => COLOR_INBOX,
        OutlineImportTarget::Project { .. } | OutlineImportTarget::CreateProjects { .. } => {
            COLOR_PROJECTS
        }
    };

    // Snapshot per-frame input before inner widgets consume it.
    let input_pointer = ui.input().pointer;
    let input_pressed = ui.input().pressed;
    let input_released = ui.input().released;
    let input_down = ui.input().down;
    let escape_pressed = is_escape_pressed(ui.input());
    let ctrl_or_cmd_enter = is_ctrl_or_cmd_enter(ui.input());
    let just_opened = state.just_opened;

    // Ensure cached parse stats match current draft before rendering summary bar.
    let _ = state.ensure_parsed(ctx.now_local);
    let mut stats = state.cached_stats;
    let mut can_import = !state.cached_doc.is_empty();

    let mut import_clicked = false;
    let mut cancel_clicked = false;
    let mut paste_clipboard_clicked = false;
    let mut clear_clicked = false;
    let mut textarea_focused_now = false;

    // Layer 1: Full-window dimmed scrim beneath the centered card.
    ui.key("fovea-outline-import-scrim", |ui| {
        let _ = ui
            .overlay(Place::Fill)
            .bg(scrim)
            .children_with_response(|_| {});
    });

    // Layer 2: Centered floating modal card.
    let card_resp = ui.key("fovea-outline-import-card", |ui| {
        let (_, resp) = ui
            .overlay(Place::At(geom.x, geom.y))
            .w(geom.width)
            .max_h(geom.max_height)
            .bg(palette.inspector_card_bg)
            .border(1, palette.inspector_border)
            .rounded(12)
            .shadow(28, 10, shadow_color)
            .p(16)
            .gap(10)
            .children_with_response(|ui| {
                // --- 1. Header Bar ---
                let target_badge = format!("目标：{}", state.target_label);
                let target_icon = match state.target {
                    OutlineImportTarget::Inbox => IconName::Inbox,
                    OutlineImportTarget::Project { .. }
                    | OutlineImportTarget::CreateProjects { .. } => IconName::Folders,
                };

                ui.row().w_fill().items_center().gap(8).children(|ui| {
                    ui.row()
                        .px(8)
                        .py(4)
                        .gap(5)
                        .items_center()
                        .bg(accent.alpha(if palette.is_dark { 0.20 } else { 0.13 }))
                        .rounded(7)
                        .children(|ui| {
                            ui.icon(IconName::FileText).size(14).text_color(accent);
                            ui.text("批量导入大纲清单")
                                .text_size(12)
                                .font_semibold()
                                .text_color(accent);
                        });

                    ui.row()
                        .px(8)
                        .py(3)
                        .gap(4)
                        .items_center()
                        .bg(palette.inspector_pill_bg)
                        .rounded(999)
                        .children(|ui| {
                            ui.icon(target_icon)
                                .size(12)
                                .text_color(palette.text_secondary);
                            ui.text(&target_badge)
                                .text_size(11)
                                .font_medium()
                                .text_color(palette.text_secondary)
                                .truncate();
                        });

                    ui.spacer();

                    if outline_icon_button(
                        ui,
                        palette,
                        IconName::Close,
                        "关闭批量导入大纲",
                        "关闭批量导入大纲 (Esc)",
                        false,
                        false,
                        false,
                    ) {
                        cancel_clicked = true;
                    }
                });

                // --- 2. Format Hint & Clipboard Fill Toolbar ---
                ui.row().w_fill().items_center().gap(6).children(|ui| {
                    ui.text(
                        "支持 Markdown 清单 (- [ ]) 与 TaskPaper (项目: / - 动作 / @due / @tags)",
                    )
                    .text_size(11)
                    .text_color(palette.text_muted)
                    .truncate();
                    ui.spacer();
                    if !state.draft_text.is_empty()
                        && ui
                            .button("清空")
                            .ghost()
                            .small()
                            .aria_label("清空大纲输入")
                            .clicked()
                    {
                        clear_clicked = true;
                    }
                    if ui
                        .button("从剪贴板填入")
                        .outline()
                        .small()
                        .aria_label("从剪贴板填入")
                        .tooltip("读取系统剪贴板中的 Markdown / TaskPaper 文本")
                        .clicked()
                    {
                        paste_clipboard_clicked = true;
                    }
                });

                // --- 3. Multiline Outline Textarea ---
                let textarea_resp = ui
                    .textarea(&mut state.draft_text)
                    .multiline(geom.textarea_rows)
                    .placeholder(OUTLINE_IMPORT_PLACEHOLDER)
                    .aria_label("大纲清单输入内容")
                    .w_fill()
                    .response();

                let just_focused = std::mem::take(&mut state.focus_textarea_requested);
                if just_focused {
                    ui.focus(&textarea_resp);
                }
                textarea_focused_now = textarea_resp.focused() || just_focused;
                if textarea_resp.changed() {
                    state.status_hint = None;
                }

                // Recompute cached preview immediately if user typed or edited on this pass.
                let _ = state.ensure_parsed(ctx.now_local);
                stats = state.cached_stats;
                can_import = !state.cached_doc.is_empty();
                let preview_text = format_outline_preview_summary(&stats);

                // --- 4. Live Parsed Preview Summary Bar ---
                let summary_bg = if can_import {
                    accent.alpha(if palette.is_dark { 0.16 } else { 0.09 })
                } else {
                    palette.outline_header_bg
                };
                let summary_border = if can_import {
                    accent.alpha(if palette.is_dark { 0.36 } else { 0.28 })
                } else {
                    palette.inspector_border
                };
                let summary_fg = if can_import {
                    palette.text_primary
                } else {
                    palette.text_muted
                };

                ui.column()
                    .w_fill()
                    .px(10)
                    .py(7)
                    .gap(3)
                    .bg(summary_bg)
                    .border(1, summary_border)
                    .rounded(8)
                    .children(|ui| {
                        ui.row().w_fill().items_center().gap(6).children(|ui| {
                            if can_import {
                                ui.icon(IconName::Check).size(13).text_color(accent);
                            }
                            ui.text(&preview_text)
                                .text_size(12)
                                .font_medium()
                                .text_color(summary_fg)
                                .truncate();
                        });
                        if let Some(hint) = &state.status_hint {
                            ui.text(hint)
                                .text_size(11)
                                .text_color(palette.text_secondary)
                                .truncate();
                        }
                    });

                // Hairline divider before footer.
                ui.row()
                    .w_fill()
                    .h(1)
                    .bg(palette.inspector_divider)
                    .children(|_| {});

                // --- 5. Footer Hints & Action Buttons ---
                ui.row().w_fill().items_center().gap(6).children(|ui| {
                    ui.text("Ctrl+Enter 导入 · Esc 关闭")
                        .text_size(11)
                        .text_color(palette.text_muted)
                        .truncate();
                    ui.spacer();
                    if ui
                        .button("取消")
                        .ghost()
                        .small()
                        .aria_label("取消批量导入")
                        .clicked()
                    {
                        cancel_clicked = true;
                    }
                    if ui
                        .button("导入")
                        .primary()
                        .small()
                        .disabled(!can_import)
                        .aria_label("确认导入大纲")
                        .tooltip("按当前解析结构批量创建项目与任务 (Ctrl+Enter)")
                        .clicked()
                    {
                        import_clicked = true;
                    }
                });
            });
        resp
    });

    // Record measured geometry and focus state.
    if card_resp.rect().w > 0.0 && card_resp.rect().h > 0.0 {
        state.card_rect = card_resp.rect();
    } else {
        state.card_rect = Rect::new(geom.x, geom.y, geom.width, 320.0);
    }
    state.textarea_was_focused = textarea_focused_now;
    state.just_opened = false;

    // Handle toolbar actions that mutate draft state without closing the modal.
    if clear_clicked {
        state.draft_text.clear();
        state.status_hint = None;
        state.cache_valid = false;
        let _ = state.ensure_parsed(ctx.now_local);
        state.focus_textarea_requested = true;
        return None;
    }
    if paste_clipboard_clicked {
        if let Some(mock_text) = ctx.clipboard_override {
            let mock = MockClipboard::with_text(mock_text);
            let _ = state.fill_from_clipboard(&mock);
        } else {
            let sys = SystemClipboard;
            let _ = state.fill_from_clipboard(&sys);
        }
        let _ = state.ensure_parsed(ctx.now_local);
        state.focus_textarea_requested = true;
        return None;
    }

    // --- Event Resolution Priority ---

    // 1. Escape closes the modal cleanly.
    if !just_opened && escape_pressed {
        state.close();
        return Some(OutlineImportModalAction::Close);
    }

    // 2. Explicit Cancel / Close button.
    if cancel_clicked {
        state.close();
        return Some(OutlineImportModalAction::Close);
    }

    // 3. Submit (`[导入]` button or `Ctrl+Enter` / `Cmd+Enter`) when parsed outline is non-empty.
    if (import_clicked || ctrl_or_cmd_enter) && can_import {
        let document = state.cached_doc.clone();
        let target = state.target.clone();
        state.close();
        return Some(OutlineImportModalAction::Import { document, target });
    }

    // 4. Clicking on the dimmed backdrop outside the centered card dismisses cleanly.
    if !just_opened && state.card_rect.w > 0.0 {
        let outside_card = input_pointer.is_some_and(|(px, py)| !state.card_rect.contains(px, py));
        if input_pressed && outside_card {
            state.backdrop_pressed = !input_released;
            state.close();
            return Some(OutlineImportModalAction::Close);
        } else if input_released && state.backdrop_pressed {
            state.backdrop_pressed = false;
            if outside_card {
                state.close();
                return Some(OutlineImportModalAction::Close);
            }
        } else if !input_down {
            state.backdrop_pressed = false;
        }
    }

    None
}

fn is_ctrl_or_cmd_enter(input: &Input) -> bool {
    let shortcut_match = input
        .shortcuts
        .iter()
        .any(|s| s.key == KeyCode::Named(Key::Enter) && (s.mods.ctrl || s.mods.cmd) && !s.mods.alt);
    let key_match = input.command && input.keys.contains(&Key::Enter);
    shortcut_match || key_match
}

fn is_escape_pressed(input: &Input) -> bool {
    input.keys.contains(&Key::Escape)
        || input
            .shortcuts
            .iter()
            .any(|s| s.key == KeyCode::Named(Key::Escape))
}

// ---------------------------------------------------------------------------
// 6. Comprehensive Unit & CPUI Offscreen Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use chrono::NaiveDate;
    use cpui::accesskit::Role;
    use cpui::{App, Context, Key, Offscreen, Rect, Shortcut, Theme, Ui};
    use fovea_core::domain::outline_text::{
        OutlineExportFormat, OutlineSummaryStats, parse_structured_outline,
    };
    use fovea_core::storage::OutlineImportTarget;
    use fovea_core::{CreateTaskInput, Storage, TaskViewFilter};

    use super::{
        ClipboardProvider, MockClipboard, OUTLINE_IMPORT_VIEWPORT_MARGIN, OutlineImportModalAction,
        OutlineImportModalState, OutlineImportRenderContext, copy_tasks_outline_to_clipboard,
        decode_win32_unicode_clipboard, encode_win32_unicode_clipboard,
        format_outline_preview_summary, looks_like_structured_outline_paste,
        render_outline_import_modal,
    };
    use crate::theme::{fovea_dark_theme, fovea_light_theme};

    fn sample_now() -> chrono::NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap()
    }

    fn new_headless_context(mut theme: Theme) -> Context {
        theme.motion = 0.0;
        Context::new(theme)
    }

    fn find_node_bounds(ctx: &Context, role: Role, label: &str) -> Option<cpui::accesskit::Rect> {
        let update = ctx.accessibility();
        update.nodes.iter().find_map(|(_, node)| {
            let matches_label = node.label() == Some(label) || node.value() == Some(label);
            if node.role() == role && matches_label {
                node.bounds()
            } else {
                None
            }
        })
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

    fn click_node<A: App>(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut A,
        role: Role,
        label: &str,
        at: Instant,
    ) {
        let bounds = find_node_bounds(ctx, role, label)
            .unwrap_or_else(|| panic!("expected node role={role:?} label='{label}'"));
        let cx = ((bounds.x0 + bounds.x1) / 2.0) as f32;
        let cy = ((bounds.y0 + bounds.y1) / 2.0) as f32;
        click_point(ctx, target, app, (cx, cy), at);
    }

    struct OutlineImportHarness {
        state: OutlineImportModalState,
        now_local: chrono::NaiveDateTime,
        mock_clipboard: Option<String>,
        actions: Vec<OutlineImportModalAction>,
        under_btn_rect: Rect,
        under_btn_clicks: usize,
    }

    impl OutlineImportHarness {
        fn new(mock_clipboard: Option<String>) -> Self {
            Self {
                state: OutlineImportModalState::new(),
                now_local: sample_now(),
                mock_clipboard,
                actions: Vec::new(),
                under_btn_rect: Rect::default(),
                under_btn_clicks: 0,
            }
        }
    }

    impl App for OutlineImportHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            ui.column().w_fill().h_fill().p(12).children(|ui| {
                let under = ui.button("底层按钮").small().response();
                self.under_btn_rect = under.rect();
                if under.clicked() {
                    self.under_btn_clicks += 1;
                }
            });

            let ctx = match self.mock_clipboard.as_deref() {
                Some(text) => OutlineImportRenderContext::with_mock_clipboard(self.now_local, text),
                None => OutlineImportRenderContext::new(self.now_local),
            };
            if let Some(action) = render_outline_import_modal(ui, &mut self.state, &ctx) {
                self.actions.push(action);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Unit Tests
    // -----------------------------------------------------------------------

    #[test]
    fn unit_looks_like_structured_outline_paste_filters_ordinary_single_line_text() {
        // Ordinary single-line pastes must NOT trigger structured outline import.
        assert!(!looks_like_structured_outline_paste(""));
        assert!(!looks_like_structured_outline_paste("   \n  "));
        assert!(!looks_like_structured_outline_paste("买咖啡豆"));
        assert!(!looks_like_structured_outline_paste("修复登录按钮对齐问题"));
        assert!(!looks_like_structured_outline_paste(
            "发送邮件给 alice@example.com 确认预算"
        ));

        // Single-line Markdown checklist or TaskPaper directives DO trigger.
        assert!(looks_like_structured_outline_paste("- [ ] 买咖啡豆"));
        assert!(looks_like_structured_outline_paste("* [x] 核对账单"));
        assert!(looks_like_structured_outline_paste("1. [ ] 提交周报"));
        assert!(looks_like_structured_outline_paste(
            "交周报 @due(周五 18:00)"
        ));
        assert!(looks_like_structured_outline_paste(
            "- 准备演示 @tags(工作) @flagged"
        ));

        // Multi-line lists DO trigger.
        assert!(looks_like_structured_outline_paste("买牛奶\n回复邮件"));
        assert!(looks_like_structured_outline_paste(
            "项目A:\n\t- 动作1\n\t- 动作2"
        ));
    }

    #[test]
    fn unit_win32_utf16_clipboard_codec_roundtrips_cjk_emoji_crlf_and_nul_truncation() {
        let sample = "项目清单 🚀:\n\t- 核对中文与 Emoji ✅ @tags(工作, 重点)\n\t\t多行备注";
        let encoded = encode_win32_unicode_clipboard(sample);
        assert_eq!(encoded.last(), Some(&0u16), "must be NUL-terminated");
        assert_eq!(decode_win32_unicode_clipboard(&encoded), sample);

        // Trailing garbage after the first NUL unit must be ignored safely.
        let mut with_garbage = encoded;
        with_garbage.extend_from_slice(&[b'X' as u16, b'Y' as u16]);
        assert_eq!(decode_win32_unicode_clipboard(&with_garbage), sample);
    }

    #[test]
    fn unit_mock_clipboard_copy_export_and_reimport_roundtrip() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        let root = storage
            .create_task(CreateTaskInput {
                title: "导出测试根任务".to_string(),
                note: Some("备注行一\n备注行二".to_string()),
                flagged: true,
                estimated_minutes: Some(45),
                ..CreateTaskInput::default()
            })
            .expect("create root task");
        let _child = storage
            .create_task(CreateTaskInput {
                title: "导出测试子任务".to_string(),
                parent_task_id: Some(root.id),
                ..CreateTaskInput::default()
            })
            .expect("create child task");

        let views = storage
            .list_inbox_tasks_filtered(TaskViewFilter::All, sample_now())
            .expect("list inbox");

        let mut clip = MockClipboard::empty();
        let written =
            copy_tasks_outline_to_clipboard(&mut clip, &views, OutlineExportFormat::TaskPaper)
                .expect("copy outline to mock clipboard");
        assert_eq!(clip.read_text().unwrap().as_deref(), Some(written.as_str()));
        assert!(looks_like_structured_outline_paste(&written));

        let doc = parse_structured_outline(&written, sample_now());
        assert_eq!(doc.root_tasks.len(), 1);
        assert_eq!(doc.root_tasks[0].children.len(), 1);
        assert!(doc.root_tasks[0].flagged);
        assert_eq!(doc.root_tasks[0].estimated_minutes, Some(45));
    }

    #[test]
    fn unit_format_outline_preview_summary_matches_exact_copy() {
        let empty = OutlineSummaryStats::default();
        assert!(format_outline_preview_summary(&empty).contains("暂未识别"));

        let full = OutlineSummaryStats {
            project_count: 1,
            total_task_count: 8,
            root_task_count: 5,
            subtask_count: 3,
            unique_tag_count: 2,
            max_depth: 3,
        };
        assert_eq!(
            format_outline_preview_summary(&full),
            "已识别：1 个项目 · 8 条动作（含 3 条子动作、2 个标签）"
        );

        let tasks_only = OutlineSummaryStats {
            project_count: 0,
            total_task_count: 3,
            root_task_count: 3,
            subtask_count: 0,
            unique_tag_count: 0,
            max_depth: 1,
        };
        assert_eq!(
            format_outline_preview_summary(&tasks_only),
            "已识别：3 条动作"
        );
    }

    #[test]
    fn unit_modal_state_fill_from_clipboard_and_live_preview_cache() {
        let now = sample_now();
        let mut state = OutlineImportModalState::new();
        state.open(OutlineImportTarget::Inbox, "收件箱", None);

        let empty_clip = MockClipboard::empty();
        assert!(!state.fill_from_clipboard(&empty_clip));
        assert!(state.status_hint.is_some());

        let rich_clip = MockClipboard::with_text(
            "年度规划:\n\t- 制定目标 @tags(工作, 重点)\n\t\t- 拆解季度里程碑\n",
        );
        assert!(state.fill_from_clipboard(&rich_clip));
        assert_eq!(
            state.preview_summary(now),
            "已识别：1 个项目 · 2 条动作（含 1 条子动作、2 个标签）"
        );
    }

    #[test]
    fn unit_modal_state_reparses_date_only_directives_when_default_times_change() {
        use fovea_core::{DefaultTimes, TimeOfDay};

        let now = sample_now();
        let mut state = OutlineImportModalState::new();
        state.open(
            OutlineImportTarget::Inbox,
            "收件箱",
            Some(
                "- [ ] 仅日期 @due(2026-12-20)\n- [ ] 写明时刻 @due(2026-12-20 09:00)".to_string(),
            ),
        );
        let dues = |state: &mut OutlineImportModalState| -> Vec<String> {
            let (doc, _) = state.ensure_parsed(now);
            doc.root_tasks
                .iter()
                .map(|task| task.due_at.as_ref().unwrap().as_str().to_string())
                .collect()
        };

        // Factory default for due dates until the host pushes the preference.
        assert_eq!(dues(&mut state), ["2026-12-20T17:00", "2026-12-20T09:00"]);

        // Changing the preference invalidates the cached parse of the unchanged draft.
        let evening = DefaultTimes::FACTORY.with_kind(
            fovea_core::ScheduleKind::Due,
            TimeOfDay::new(21, 30).unwrap(),
        );
        state.set_default_times(evening);
        assert_eq!(dues(&mut state), ["2026-12-20T21:30", "2026-12-20T09:00"]);

        // The preference outlives closing and reopening the modal.
        state.close();
        state.open(
            OutlineImportTarget::Inbox,
            "收件箱",
            Some("- [ ] 再次粘贴 @due(12/25)".to_string()),
        );
        assert_eq!(dues(&mut state), ["2026-12-25T21:30"]);
    }

    // -----------------------------------------------------------------------
    // CPUI Offscreen Tests
    // -----------------------------------------------------------------------

    #[test]
    fn offscreen_live_preview_and_import_button_submit() {
        let mut target = Offscreen::new(980.0, 680.0, 1.0).expect("offscreen");
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut app = OutlineImportHarness::new(None);

        let t0 = Instant::now();
        let outline = "\
发布冲刺: @parallel(false) @autodone(true)
\t- 编写发布说明 @due(周五 18:00) @tags(工作, 发布) @flagged
\t\t- 补全变更日志
\t- 回归测试
";
        app.state.open(
            OutlineImportTarget::CreateProjects { folder_id: None },
            "自动创建项目",
            Some(outline.to_string()),
        );
        ctx.input.time = Some(t0);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.state.is_open);
        assert_eq!(
            app.state.preview_summary(sample_now()),
            "已识别：1 个项目 · 3 条动作（含 1 条子动作、2 个标签）"
        );

        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "确认导入大纲",
            t0 + Duration::from_millis(40),
        );

        assert!(!app.state.is_open);
        assert_eq!(app.actions.len(), 1);
        match &app.actions[0] {
            OutlineImportModalAction::Import { document, target } => {
                assert_eq!(
                    *target,
                    OutlineImportTarget::CreateProjects { folder_id: None }
                );
                assert_eq!(document.projects.len(), 1);
                assert_eq!(document.projects[0].title, "发布冲刺");
                assert_eq!(document.stats().total_task_count, 3);
            }
            other => panic!("expected Import action, got {other:?}"),
        }
    }

    #[test]
    fn offscreen_ctrl_enter_submits_and_escape_cancels() {
        let mut target = Offscreen::new(960.0, 640.0, 1.0).expect("offscreen");
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut app = OutlineImportHarness::new(None);

        let mut t = Instant::now();
        app.state.open(
            OutlineImportTarget::Inbox,
            "收件箱",
            Some("- [ ] 任务 A\n  - [ ] 子任务 A1\n".to_string()),
        );
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);

        // Ctrl+Enter submits immediately and closes modal.
        t += Duration::from_millis(30);
        ctx.input.shortcuts.push(Shortcut::command(Key::Enter));
        ctx.input.command = true;
        ctx.input.push_key(Key::Enter);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);

        assert!(!app.state.is_open);
        assert!(matches!(
            app.actions.last(),
            Some(OutlineImportModalAction::Import { document, .. })
                if document.stats().total_task_count == 2
        ));

        // Reopen and press Esc -> emits Close without importing.
        app.actions.clear();
        app.state.open(
            OutlineImportTarget::Inbox,
            "收件箱",
            Some("- [ ] 未提交草稿".to_string()),
        );
        t += Duration::from_millis(30);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);

        t += Duration::from_millis(30);
        ctx.input.push_key(Key::Escape);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);

        assert!(!app.state.is_open);
        assert_eq!(app.actions, vec![OutlineImportModalAction::Close]);
    }

    #[test]
    fn offscreen_paste_from_clipboard_button_and_clear_button() {
        let sample_clip = "- [ ] 第一项 @tags(生活)\n- [ ] 第二项 @flagged\n";
        let mut target = Offscreen::new(960.0, 640.0, 1.0).expect("offscreen");
        let mut ctx = new_headless_context(fovea_dark_theme());
        let mut app = OutlineImportHarness::new(Some(sample_clip.to_string()));

        let mut t = Instant::now();
        app.state.open(OutlineImportTarget::Inbox, "收件箱", None);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.state.draft_text.is_empty());

        // Click `[从剪贴板填入]` -> fills draft and updates preview stats live.
        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "从剪贴板填入",
            t,
        );
        assert_eq!(app.state.draft_text, sample_clip);
        assert_eq!(
            app.state.preview_summary(sample_now()),
            "已识别：2 条动作（含 1 个标签）"
        );

        // Run a settle frame so `[清空]` button is laid out, then click it.
        t += Duration::from_millis(40);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);

        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "清空大纲输入",
            t,
        );
        assert!(app.state.draft_text.is_empty());
        assert!(app.state.preview_summary(sample_now()).contains("暂未识别"));
    }

    #[test]
    fn offscreen_backdrop_click_dismisses_without_click_through() {
        let mut target = Offscreen::new(960.0, 640.0, 1.0).expect("offscreen");
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut app = OutlineImportHarness::new(None);

        let mut t = Instant::now();
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);
        let under_pt = (
            app.under_btn_rect.x + app.under_btn_rect.w * 0.5,
            app.under_btn_rect.y + app.under_btn_rect.h * 0.5,
        );

        app.state.open(OutlineImportTarget::Inbox, "收件箱", None);
        t += Duration::from_millis(20);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(!app.state.card_rect().contains(under_pt.0, under_pt.1));

        click_point(
            &mut ctx,
            &mut target,
            &mut app,
            under_pt,
            t + Duration::from_millis(20),
        );
        assert!(!app.state.is_open);
        assert_eq!(app.actions, vec![OutlineImportModalAction::Close]);
        assert_eq!(
            app.under_btn_clicks, 0,
            "clicking dimmed backdrop must never pass through to underlying UI"
        );
    }

    #[test]
    fn offscreen_light_dark_150_dpi_and_30_idle_frames_zero_repaint() {
        let sample_outline = "\
桌面端优化项目: @parallel(false) @autodone(true)
\t- 完成大纲剪贴板导入导出 @flagged @tags(核心, OPT21) @due(周五 18:00) @estimate(1h30m)
\t\t- 验证 150% DPI 布局与浅深双主题
\t\t- 验证 30 帧稳态零重绘
";

        // 1. Viewport & bounding-box invariants across Light/Dark at 100% and 150% DPI.
        let cases = [
            ("light-100", fovea_light_theme(), 1120.0, 740.0, 1.0),
            ("dark-100", fovea_dark_theme(), 840.0, 560.0, 1.0),
            ("light-150", fovea_light_theme(), 840.0, 560.0, 1.5),
            ("dark-150", fovea_dark_theme(), 1120.0, 740.0, 1.5),
        ];

        for (label, theme, vw, vh, scale) in cases {
            let mut target = Offscreen::new(vw, vh, scale).expect("offscreen");
            let mut ctx = new_headless_context(theme);
            let mut app = OutlineImportHarness::new(None);
            app.state.open(
                OutlineImportTarget::Inbox,
                "收件箱",
                Some(sample_outline.to_string()),
            );

            let _ = ctx.frame(&mut target, &mut app);
            let out = ctx.frame(&mut target, &mut app);
            assert!(out.drawn, "{label}: expected drawn frame");

            let card = app.state.card_rect();
            assert!(
                card.x >= OUTLINE_IMPORT_VIEWPORT_MARGIN - 1.0
                    && card.y >= OUTLINE_IMPORT_VIEWPORT_MARGIN - 1.0
                    && card.right() <= vw - OUTLINE_IMPORT_VIEWPORT_MARGIN + 1.0
                    && card.bottom() <= vh - OUTLINE_IMPORT_VIEWPORT_MARGIN + 1.0,
                "{label}: Outline Import card {card:?} overflowed viewport ({vw}x{vh})"
            );
        }

        // 2. Real animated theme: 30 consecutive idle frames maintain `repaint == false`
        //    in both closed and open states at 150% DPI.
        let mut target = Offscreen::new(960.0, 640.0, 1.5).expect("offscreen");
        let mut ctx = Context::new(fovea_light_theme());
        let mut app = OutlineImportHarness::new(None);
        let mut now = Instant::now();

        let assert_30_idle = |label: &str,
                              ctx: &mut Context,
                              target: &mut Offscreen,
                              app: &mut OutlineImportHarness,
                              now: &mut Instant| {
            for _ in 0..24 {
                *now += Duration::from_millis(32);
                ctx.input.time = Some(*now);
                let out = ctx.frame(target, app);
                assert!(out.drawn);
                if !out.repaint {
                    break;
                }
            }
            for frame_idx in 0..30 {
                *now += Duration::from_millis(16);
                ctx.input.time = Some(*now);
                let out = ctx.frame(target, app);
                assert!(
                    !out.repaint,
                    "{label}: idle frame #{frame_idx} must keep repaint == false"
                );
            }
        };

        assert_30_idle("closed", &mut ctx, &mut target, &mut app, &mut now);

        app.state.open(
            OutlineImportTarget::Inbox,
            "收件箱",
            Some(sample_outline.to_string()),
        );
        assert_30_idle("open-populated", &mut ctx, &mut target, &mut app, &mut now);
    }
}
