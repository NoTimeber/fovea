//! Zero-dependency note hyperlink extraction, safe system browser launch, and inline expanded
//! multiline note reading state machine & CPUI components (`OPT-08`).
//!
//! Designed for zero external crate overhead and strict security boundaries:
//! 1. **Smart URL Extraction ([`extract_note_urls`])**: detects `http://` and `https://` links in
//!    mixed Chinese/English plain-text notes (deduplicated in first-seen order), strips adjacent
//!    CJK/ASCII trailing sentence punctuation while preserving balanced parentheses/brackets (e.g.
//!    Wikipedia `https://en.wikipedia.org/wiki/GTD_(methodology)` and IPv6 literals), and formats
//!    compact domain+path labels via [`format_compact_url_label`].
//! 2. **Security-First Browser Launch ([`validate_safe_http_url`], [`open_url_with`],
//!    [`open_url_in_default_browser`])**: enforces an explicit `http://` / `https://` scheme
//!    whitelist, valid non-empty host, and zero control/whitespace/backslash/quote characters.
//!    Windows launches directly via Win32 `ShellExecuteW` without invoking `cmd.exe`; injectable
//!    `open_url_with` lets unit and `cpui::Offscreen` tests verify click flows with zero real
//!    browser popups.
//! 3. **Inline Expanded Note Reading ([`ExpandedNotesState`], [`note_expand_toggle_button`],
//!    [`render_note_link_pills`], [`render_inline_expanded_note_card`])**: lets users toggle full
//!    multiline note inspection directly on task rows without entering edit mode or opening the
//!    right-hand inspector, adapting cleanly to Light/Dark [`Palette`] themes and 150% DPI while
//!    maintaining strict `repaint == false` across idle frames.

use std::collections::HashSet;
use std::hash::Hash;

use cpui::accesskit::Role;
use cpui::{Color, CursorIcon, Font, FontWeight, IconName, Key, Painter, Rect, Response, Ui};
use fovea_core::TaskItemView;
use uuid::Uuid;

use crate::theme::Palette;
use crate::widgets::{canvas_activated, focusable_button_canvas};

// ---------------------------------------------------------------------------
// 1. Constants & Error Types
// ---------------------------------------------------------------------------

/// Maximum accepted URL length in bytes when validating links for system browser launch.
pub const MAX_SAFE_URL_BYTES: usize = 4096;

/// Fixed logical height of a clickable note hyperlink capsule pill.
pub const NOTE_LINK_PILL_HEIGHT: f32 = 22.0;

/// Maximum logical width of a single hyperlink capsule pill before ellipsis truncation.
pub const NOTE_LINK_PILL_MAX_WIDTH: f32 = 240.0;

/// Default maximum character count used by [`format_compact_url_label`] inside link pills.
pub const DEFAULT_NOTE_LINK_LABEL_MAX_CHARS: usize = 34;

/// Default left indentation (in logical pixels) for [`render_inline_expanded_note_card`],
/// aligning the reading card under a task row's title gutter.
pub const DEFAULT_EXPANDED_NOTE_INDENT: f32 = 34.0;

/// Maximum number of explicit text lines rendered inside an inline expanded note preview card
/// before showing a compact overflow hint (keeps virtualized task lists responsive).
pub const MAX_INLINE_NOTE_PREVIEW_LINES: usize = 16;

const COLOR_WHITE: Color = Color::hex(0xFFFFFF);

/// Error returned when validating or opening a note hyperlink in the system browser.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NoteLinkError {
    /// Input URL was empty or whitespace-only.
    #[error("链接为空")]
    EmptyUrl,
    /// Scheme was neither `http://` nor `https://` (e.g. `file://`, `javascript:`, local paths).
    #[error("仅允许打开 http:// 或 https:// 协议链接")]
    UnsupportedScheme,
    /// Input contained control characters, newlines, NUL bytes, whitespace, quotes, or backslashes.
    #[error("链接包含非法控制字符或不安全字符")]
    IllegalCharacters,
    /// Authority lacked a valid hostname or contained an invalid port / userinfo segment.
    #[error("链接缺少有效的主机名")]
    InvalidHost,
    /// URL exceeded [`MAX_SAFE_URL_BYTES`].
    #[error("链接长度超出安全上限")]
    TooLong,
    /// Underlying OS browser launcher returned an error.
    #[error("无法唤起系统浏览器：{0}")]
    LaunchFailed(String),
}

// ---------------------------------------------------------------------------
// 2. Zero-Dependency URL Extraction, Validation & Compact Formatting
// ---------------------------------------------------------------------------

/// Validates that `raw` is a safe `http://` or `https://` URL suitable for launching in the
/// system default browser.
///
/// Security invariants enforced:
/// - Rejects any ASCII/Unicode control characters (`\0`, `\r`, `\n`, `\t`, etc.) on the raw input
///   before trimming spaces.
/// - Rejects internal whitespace, quotes (`"`), angle brackets (`<`, `>`), and backslashes (`\`).
/// - Strictly whitelists `http://` and `https://` (ASCII case-insensitive, normalized to lowercase
///   in the returned string), rejecting `file://`, `javascript:`, `data:`, `mailto:`, `ftp://`,
///   `cmd.exe`, UNC paths, and local filesystem paths.
/// - Requires a valid non-empty host (domain, IPv4, `localhost`, IDN, or bracketed IPv6 literal),
///   disallows `@` userinfo spoofing in authority, and validates any explicit `:port` (`1..=65535`).
pub fn validate_safe_http_url(raw: &str) -> Result<String, NoteLinkError> {
    if raw.chars().any(char::is_control) {
        return Err(NoteLinkError::IllegalCharacters);
    }

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(NoteLinkError::EmptyUrl);
    }
    if trimmed.len() > MAX_SAFE_URL_BYTES {
        return Err(NoteLinkError::TooLong);
    }

    let (normalized_scheme, rest) =
        if trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("https://") {
            ("https://", &trimmed[8..])
        } else if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("http://") {
            ("http://", &trimmed[7..])
        } else {
            return Err(NoteLinkError::UnsupportedScheme);
        };

    if trimmed
        .chars()
        .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '<' | '>' | '\\'))
    {
        return Err(NoteLinkError::IllegalCharacters);
    }

    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if !is_valid_http_authority(authority) {
        return Err(NoteLinkError::InvalidHost);
    }

    Ok(format!("{normalized_scheme}{rest}"))
}

fn is_valid_http_authority(authority: &str) -> bool {
    if authority.is_empty() || authority.contains('@') {
        return false;
    }

    if let Some(after_open) = authority.strip_prefix('[') {
        let Some(close_idx) = after_open.find(']') else {
            return false;
        };
        let ipv6 = &after_open[..close_idx];
        if ipv6.is_empty()
            || !ipv6.contains(':')
            || !ipv6
                .chars()
                .all(|ch| ch.is_ascii_hexdigit() || ch == ':' || ch == '.')
        {
            return false;
        }
        let remainder = &after_open[close_idx + 1..];
        if remainder.is_empty() {
            return true;
        }
        return remainder.strip_prefix(':').is_some_and(is_valid_port_str);
    }

    let (host, port_opt) = match authority.split_once(':') {
        Some((h, p)) => {
            if p.contains(':') {
                return false;
            }
            (h, Some(p))
        }
        None => (authority, None),
    };

    if let Some(port) = port_opt
        && !is_valid_port_str(port)
    {
        return false;
    }

    is_valid_hostname(host)
}

fn is_valid_port_str(port: &str) -> bool {
    !port.is_empty()
        && port.len() <= 5
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|p| p > 0)
}

fn is_valid_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return false;
    }

    let mut label_count = 0usize;
    for label in host.split('.') {
        label_count += 1;
        let char_len = label.chars().count();
        if char_len == 0 || char_len > 63 {
            return false;
        }
        if label.starts_with('-') || label.ends_with('-') {
            return false;
        }
        if !label.chars().all(|ch| {
            ch.is_ascii_alphanumeric() || ch == '-' || (!ch.is_ascii() && ch.is_alphanumeric())
        }) {
            return false;
        }
    }

    label_count > 0
}

/// Extracts all valid `http://` and `https://` URLs from `text`, preserving first-seen order and
/// removing exact duplicates.
///
/// Handles mixed Chinese/English notes, multiple URLs per line, adjacent CJK/ASCII sentence
/// punctuation stripping (`。`, `，`, `；`, `：`, `！`, `？`, `）`, `】`, `》`, `”`, `’`, `.`, `,`,
/// `;`, `:`, `!`, `?`, `"`, `'`, `>`, `]`, unmatched `)`), and preserves balanced parentheses or
/// brackets inside valid URLs such as `https://en.wikipedia.org/wiki/GTD_(methodology)` and
/// `http://[::1]:8080/api`.
pub fn extract_note_urls(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut urls = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor = 0usize;

    while cursor < bytes.len() {
        let Some(scheme_len) = match_http_scheme_at(bytes, cursor) else {
            cursor += next_char_len(text, cursor);
            continue;
        };

        // Prevent matching mid-identifier strings like `myhttp://example.com` or `ftphttps://...`.
        if let Some(prev_ch) = text[..cursor].chars().next_back()
            && prev_ch.is_ascii_alphanumeric()
        {
            cursor += scheme_len;
            continue;
        }

        let mut end = cursor + scheme_len;
        while end < bytes.len() {
            let ch = text[end..].chars().next().expect("valid UTF-8 boundary");
            if is_url_candidate_terminator(ch) {
                break;
            }
            end += ch.len_utf8();
        }

        let candidate = strip_trailing_url_punctuation(&text[cursor..end]);
        if let Ok(validated) = validate_safe_http_url(candidate)
            && seen.insert(validated.clone())
        {
            urls.push(validated);
        }

        cursor = end;
    }

    urls
}

/// Convenience wrapper around [`extract_note_urls`] accepting an `Option<&str>` note field.
pub fn extract_note_urls_from_opt(note: Option<&str>) -> Vec<String> {
    note.map(extract_note_urls).unwrap_or_default()
}

/// Returns `true` when `note` contains at least one valid `http://` or `https://` URL.
pub fn note_has_urls(note: Option<&str>) -> bool {
    note.is_some_and(|text| !extract_note_urls(text).is_empty())
}

fn match_http_scheme_at(bytes: &[u8], idx: usize) -> Option<usize> {
    if bytes.len().saturating_sub(idx) >= 8 && bytes[idx..idx + 8].eq_ignore_ascii_case(b"https://")
    {
        Some(8)
    } else if bytes.len().saturating_sub(idx) >= 7
        && bytes[idx..idx + 7].eq_ignore_ascii_case(b"http://")
    {
        Some(7)
    } else {
        None
    }
}

fn next_char_len(s: &str, byte_idx: usize) -> usize {
    s[byte_idx..]
        .chars()
        .next()
        .map(char::len_utf8)
        .unwrap_or(1)
}

fn is_url_candidate_terminator(ch: char) -> bool {
    ch.is_whitespace()
        || ch.is_control()
        || matches!(
            ch,
            '<' | '>'
                | '"'
                | '\\'
                | '^'
                | '`'
                | '{'
                | '|'
                | '}'
                | '。'
                | '，'
                | '、'
                | '；'
                | '：'
                | '！'
                | '？'
                | '（'
                | '）'
                | '【'
                | '】'
                | '《'
                | '》'
                | '「'
                | '」'
                | '『'
                | '』'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '〈'
                | '〉'
                | '〔'
                | '〕'
                | '…'
        )
}

fn strip_trailing_url_punctuation(mut slice: &str) -> &str {
    while let Some(last) = slice.chars().next_back() {
        let should_strip = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '"' | '\'' | '>' | '。' | '，' | '、' | '；'
            | '：' | '！' | '？' | '）' | '】' | '》' | '”' | '’' | '」' | '』' | '〉' | '〕'
            | '…' => true,
            ')' => {
                let opens = slice.chars().filter(|&c| c == '(').count();
                let closes = slice.chars().filter(|&c| c == ')').count();
                closes > opens
            }
            ']' => {
                let opens = slice.chars().filter(|&c| c == '[').count();
                let closes = slice.chars().filter(|&c| c == ']').count();
                closes > opens
            }
            _ => false,
        };

        if should_strip {
            slice = &slice[..slice.len() - last.len_utf8()];
        } else {
            break;
        }
    }
    slice
}

/// Formats `url` into a compact, readable label bounded to at most `max_chars` Unicode characters.
///
/// Strips `https://` / `http://`, strips redundant `www.` prefixes (when followed by a domain
/// suffix such as `www.omnigroup.com`), trims trailing `/`, and—when longer than `max_chars`—
/// preserves the domain plus a concise path head/tail summary (e.g. `omnigroup.com/omnifocus` or
/// `github.com/org/…/note_links.rs`).
pub fn format_compact_url_label(url: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }

    let trimmed = url.trim();
    let without_scheme = if trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("https://") {
        &trimmed[8..]
    } else if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("http://") {
        &trimmed[7..]
    } else {
        trimmed
    };

    let host_end = without_scheme
        .find(['/', '?', '#'])
        .unwrap_or(without_scheme.len());
    let raw_host = &without_scheme[..host_end];
    let raw_rest = &without_scheme[host_end..];

    let compact_host = if raw_host.len() > 4 && raw_host[..4].eq_ignore_ascii_case("www.") {
        let after_www = &raw_host[4..];
        if after_www.contains('.') {
            after_www
        } else {
            raw_host
        }
    } else {
        raw_host
    };

    let compact_rest = if raw_rest.contains(['?', '#']) {
        raw_rest
    } else {
        raw_rest.trim_end_matches('/')
    };

    let combined = format!("{compact_host}{compact_rest}");
    let total_chars = combined.chars().count();
    if total_chars <= max_chars {
        return combined;
    }
    if max_chars == 1 {
        return "…".to_string();
    }

    let host_chars = compact_host.chars().count();
    if !compact_rest.is_empty() && host_chars + 4 <= max_chars {
        let rest_chars: Vec<char> = compact_rest.chars().collect();
        let remaining = max_chars - host_chars - 1; // reserve 1 char for '…'
        if remaining <= 3 {
            let head: String = rest_chars.iter().take(remaining).collect();
            return format!("{compact_host}{head}…");
        }
        // Prefer preserving the full trailing `/segment` when it fits cleanly with a head prefix.
        let preferred_tail = rest_chars
            .iter()
            .rposition(|&c| c == '/')
            .map(|slash_idx| rest_chars.len() - slash_idx)
            .filter(|&seg_len| seg_len >= 2 && seg_len + 2 <= remaining);
        let tail_len = preferred_tail.unwrap_or_else(|| remaining - (remaining / 2).max(1));
        let head_len = remaining - tail_len;
        let head: String = rest_chars.iter().take(head_len).collect();
        let tail: String = rest_chars
            .iter()
            .skip(rest_chars.len().saturating_sub(tail_len))
            .collect();
        return format!("{compact_host}{head}…{tail}");
    }

    let prefix: String = combined.chars().take(max_chars - 1).collect();
    format!("{prefix}…")
}

// ---------------------------------------------------------------------------
// 3. Safe Default Browser Launching (Injectable + Zero-Dependency Win32 FFI)
// ---------------------------------------------------------------------------

/// Validates `raw_url` with [`validate_safe_http_url`] and invokes `opener` with the normalized,
/// validated URL.
///
/// Using this injectable entry point allows unit and `cpui::Offscreen` tests to assert exact click
/// targets and rejection behavior without ever opening a real browser window.
pub fn open_url_with<F>(raw_url: &str, opener: F) -> Result<String, NoteLinkError>
where
    F: FnOnce(&str) -> Result<(), String>,
{
    let validated = validate_safe_http_url(raw_url)?;
    opener(&validated).map_err(NoteLinkError::LaunchFailed)?;
    Ok(validated)
}

/// Strictly validates `raw_url` (`http://` / `https://` only) and opens it in the system's default
/// web browser.
///
/// - **Windows**: calls Win32 `ShellExecuteW` (`lpOperation = "open"`, `SW_SHOWNORMAL`) directly
///   via `shell32` with zero external crate dependencies and without `cmd.exe`.
/// - **macOS**: invokes `/usr/bin/open` with the validated URL as a single direct argument.
/// - **Linux / other Unix**: invokes `xdg-open` with the validated URL as a single direct argument.
pub fn open_url_in_default_browser(raw_url: &str) -> Result<String, NoteLinkError> {
    open_url_with(raw_url, launch_validated_url_in_os_browser)
}

#[cfg(windows)]
fn launch_validated_url_in_os_browser(validated_url: &str) -> Result<(), String> {
    use std::ffi::{OsStr, c_void};
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};

    type Hwnd = *mut c_void;
    type Hinstance = isize;
    const SW_SHOWNORMAL: i32 = 1;

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(
            hwnd: Hwnd,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> Hinstance;
    }

    let operation: Vec<u16> = OsStr::new("open")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let file: Vec<u16> = OsStr::new(validated_url)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    // SAFETY: `operation` and `file` are valid NUL-terminated UTF-16 slices alive for the full
    // duration of the `ShellExecuteW` call. `validated_url` is strictly whitelisted to `http://`
    // or `https://` with zero control characters or embedded NULs.
    let result = unsafe {
        ShellExecuteW(
            null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };

    // Per Win32 documentation, `ShellExecuteW` returns a value > 32 on success.
    if result > 32 {
        Ok(())
    } else {
        Err(format!("ShellExecuteW 返回错误码 {result}"))
    }
}

#[cfg(target_os = "macos")]
fn launch_validated_url_in_os_browser(validated_url: &str) -> Result<(), String> {
    use std::process::{Command, Stdio};

    Command::new("/usr/bin/open")
        .arg(validated_url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|err| format!("启动 /usr/bin/open 失败：{err}"))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn launch_validated_url_in_os_browser(validated_url: &str) -> Result<(), String> {
    use std::process::{Command, Stdio};

    Command::new("xdg-open")
        .arg(validated_url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|err| format!("启动 xdg-open 失败：{err}"))
}

#[cfg(not(any(windows, unix)))]
fn launch_validated_url_in_os_browser(_validated_url: &str) -> Result<(), String> {
    Err("当前平台不支持唤起默认浏览器".to_string())
}

// ---------------------------------------------------------------------------
// 4. Inline Expanded Note Reading State Machine
// ---------------------------------------------------------------------------

/// In-memory state machine tracking task rows whose full multiline notes are currently expanded
/// inline for read-only reading (`OPT-08`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExpandedNotesState {
    expanded_task_ids: HashSet<Uuid>,
}

impl ExpandedNotesState {
    /// Creates an empty [`ExpandedNotesState`] with all task notes collapsed.
    pub fn new() -> Self {
        Self {
            expanded_task_ids: HashSet::new(),
        }
    }

    /// Toggles inline expanded note reading for `task_id`, returning its new state
    /// (`true` = expanded, `false` = collapsed).
    pub fn toggle(&mut self, task_id: Uuid) -> bool {
        if self.expanded_task_ids.remove(&task_id) {
            false
        } else {
            self.expanded_task_ids.insert(task_id);
            true
        }
    }

    /// Returns `true` if `task_id` currently has its inline note reading card expanded.
    pub fn is_expanded(&self, task_id: Uuid) -> bool {
        self.expanded_task_ids.contains(&task_id)
    }

    /// Marks `task_id` as expanded. Returns `true` if the state changed.
    pub fn expand(&mut self, task_id: Uuid) -> bool {
        self.expanded_task_ids.insert(task_id)
    }

    /// Collapses `task_id`. Returns `true` if it was previously expanded.
    pub fn collapse(&mut self, task_id: Uuid) -> bool {
        self.expanded_task_ids.remove(&task_id)
    }

    /// Collapses every currently expanded task note.
    pub fn clear(&mut self) {
        self.expanded_task_ids.clear();
    }

    /// Retains only task IDs present in `valid_ids`, pruning deleted or hidden tasks.
    pub fn retain_valid(&mut self, valid_ids: &HashSet<Uuid>) {
        self.expanded_task_ids.retain(|id| valid_ids.contains(id));
    }

    /// Retains only task IDs that exist in `items` and still have a non-empty note.
    pub fn retain_with_notes(&mut self, items: &[TaskItemView]) {
        let valid_with_notes: HashSet<Uuid> = items
            .iter()
            .filter(|item| {
                item.task
                    .note
                    .as_deref()
                    .is_some_and(|n| !n.trim().is_empty())
            })
            .map(|item| item.task.id)
            .collect();
        self.retain_valid(&valid_with_notes);
    }

    /// Returns the number of currently expanded task notes.
    pub fn len(&self) -> usize {
        self.expanded_task_ids.len()
    }

    /// Returns `true` when no task notes are currently expanded.
    pub fn is_empty(&self) -> bool {
        self.expanded_task_ids.is_empty()
    }

    /// Borrows the underlying set of expanded task UUIDs.
    pub fn expanded_ids(&self) -> &HashSet<Uuid> {
        &self.expanded_task_ids
    }
}

// ---------------------------------------------------------------------------
// 5. Visual Tokens & Theme Adaptation Helpers
// ---------------------------------------------------------------------------

/// Resolved Light/Dark visual tokens for clickable note hyperlink capsules.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NoteLinkPillVisual {
    pub bg: Color,
    pub hover_bg: Color,
    pub pressed_bg: Color,
    pub border: Color,
    pub hover_border: Color,
    pub fg: Color,
    pub icon_fg: Color,
    pub arrow_fg: Color,
}

/// Resolves theme-adaptive colors for note hyperlink pills across Light/Dark [`Palette`]s and
/// standard vs selected blue task card surfaces.
pub fn resolve_note_link_pill_visual(
    palette: &Palette,
    on_selected_card: bool,
) -> NoteLinkPillVisual {
    let accent = palette.toolbar_active_fg;
    if on_selected_card {
        let base = palette.selected_card_bg;
        if palette.is_dark {
            NoteLinkPillVisual {
                bg: base.mix(COLOR_WHITE, 0.10),
                hover_bg: base.mix(COLOR_WHITE, 0.18),
                pressed_bg: base.mix(COLOR_WHITE, 0.25),
                border: accent.alpha(0.45),
                hover_border: accent.alpha(0.75),
                fg: accent,
                icon_fg: accent,
                arrow_fg: accent.alpha(0.78),
            }
        } else {
            NoteLinkPillVisual {
                bg: COLOR_WHITE.alpha(0.68),
                hover_bg: COLOR_WHITE.alpha(0.92),
                pressed_bg: palette.toolbar_active_bg,
                border: accent.alpha(0.32),
                hover_border: accent.alpha(0.62),
                fg: accent,
                icon_fg: accent,
                arrow_fg: accent.alpha(0.76),
            }
        }
    } else {
        let base = palette.inspector_card_bg;
        if palette.is_dark {
            NoteLinkPillVisual {
                bg: base.mix(accent, 0.14),
                hover_bg: base.mix(accent, 0.24),
                pressed_bg: base.mix(accent, 0.34),
                border: accent.alpha(0.38),
                hover_border: accent.alpha(0.68),
                fg: accent,
                icon_fg: accent,
                arrow_fg: accent.alpha(0.76),
            }
        } else {
            NoteLinkPillVisual {
                bg: base.mix(accent, 0.08),
                hover_bg: base.mix(accent, 0.15),
                pressed_bg: base.mix(accent, 0.22),
                border: accent.alpha(0.28),
                hover_border: accent.alpha(0.56),
                fg: accent,
                icon_fg: accent,
                arrow_fg: accent.alpha(0.74),
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ExpandedCardSurface {
    bg: Color,
    border: Color,
    accent_bar: Color,
    header_fg: Color,
    body_fg: Color,
    muted_fg: Color,
    divider: Color,
}

fn resolve_expanded_card_surface(palette: &Palette, selected: bool) -> ExpandedCardSurface {
    if selected {
        if palette.is_dark {
            ExpandedCardSurface {
                bg: palette.selected_card_bg.mix(palette.stage_bg, 0.42),
                border: palette.toolbar_active_fg.alpha(0.30),
                accent_bar: palette.toolbar_active_fg.alpha(0.72),
                header_fg: palette.selected_meta_fg,
                body_fg: palette.selected_card_fg,
                muted_fg: palette.selected_placeholder_fg,
                divider: palette.toolbar_active_fg.alpha(0.22),
            }
        } else {
            ExpandedCardSurface {
                bg: COLOR_WHITE.alpha(0.66),
                border: palette.toolbar_active_fg.alpha(0.24),
                accent_bar: palette.toolbar_active_fg.alpha(0.62),
                header_fg: palette.selected_meta_fg,
                body_fg: palette.selected_card_fg,
                muted_fg: palette.selected_placeholder_fg,
                divider: palette.toolbar_active_fg.alpha(0.18),
            }
        }
    } else if palette.is_dark {
        ExpandedCardSurface {
            bg: palette.inspector_card_bg,
            border: palette.inspector_border,
            accent_bar: palette.toolbar_active_fg.alpha(0.58),
            header_fg: palette.text_muted,
            body_fg: palette.text_secondary,
            muted_fg: palette.text_muted,
            divider: palette.inspector_divider,
        }
    } else {
        ExpandedCardSurface {
            bg: palette.outline_bg,
            border: palette.inspector_border,
            accent_bar: palette.toolbar_active_fg.alpha(0.50),
            header_fg: palette.text_muted,
            body_fg: palette.text_secondary,
            muted_fg: palette.text_muted,
            divider: palette.inspector_divider,
        }
    }
}

// ---------------------------------------------------------------------------
// 6. CPUI Components: Link Pills, Note Toggle Icon & Inline Expanded Note Card
// ---------------------------------------------------------------------------

/// Result returned by [`render_note_link_pills`] and [`render_note_link_pills_with_palette`].
#[derive(Debug)]
pub struct NoteLinkPillsResult {
    /// Validated `http://` / `https://` URL activated this frame, if any.
    pub clicked_url: Option<String>,
    /// Underlying [`Response`] of each rendered link capsule (for drag-drop exclusion).
    pub responses: Vec<Response>,
    /// Total number of valid unique URL pills rendered.
    pub link_count: usize,
}

/// Renders a wrapping flow row of compact clickable hyperlink capsules for any valid `http://` /
/// `https://` URLs found in `note`, deriving [`Palette`] from the active CPUI theme.
///
/// Declares zero widgets when `note` contains no valid links.
pub fn render_note_link_pills(ui: &mut Ui<'_>, note: Option<&str>) -> NoteLinkPillsResult {
    let urls = extract_note_urls_from_opt(note);
    if urls.is_empty() {
        return NoteLinkPillsResult {
            clicked_url: None,
            responses: Vec::new(),
            link_count: 0,
        };
    }
    let palette = Palette::from_theme(&ui.theme());
    render_note_link_pills_with_palette(ui, &palette, "note_links", &urls, false, false)
}

/// Renders a wrapping flow row of compact clickable hyperlink capsules (`🔗 omnigroup.com/... ↗`)
/// reusing an existing [`Palette`].
///
/// Re-validates every entry through [`validate_safe_http_url`] so unsafe inputs can never be
/// rendered or emitted as `clicked_url`.
pub fn render_note_link_pills_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    id_scope: impl Hash,
    urls: &[String],
    on_selected_card: bool,
    disabled: bool,
) -> NoteLinkPillsResult {
    let safe_urls: Vec<String> = urls
        .iter()
        .filter_map(|raw| validate_safe_http_url(raw).ok())
        .collect();
    if safe_urls.is_empty() {
        return NoteLinkPillsResult {
            clicked_url: None,
            responses: Vec::new(),
            link_count: 0,
        };
    }

    let visual = resolve_note_link_pill_visual(palette, on_selected_card);
    let mut clicked_url: Option<String> = None;
    let mut responses = Vec::with_capacity(safe_urls.len());

    ui.key(("note_link_pills", id_scope), |ui| {
        ui.flow()
            .w_fill()
            .gap_x(6)
            .gap_y(4)
            .items_center()
            .children(|ui| {
                for (idx, url) in safe_urls.iter().enumerate() {
                    let compact = format_compact_url_label(url, DEFAULT_NOTE_LINK_LABEL_MAX_CHARS);
                    let (activated, resp) = ui.key(("pill", idx, url.as_str()), |ui| {
                        note_link_pill_button(ui, visual, url, &compact, disabled)
                    });
                    if activated && clicked_url.is_none() {
                        clicked_url = Some(url.clone());
                    }
                    responses.push(resp);
                }
            });
    });

    NoteLinkPillsResult {
        clicked_url,
        responses,
        link_count: safe_urls.len(),
    }
}

/// Renders hyperlink capsules extracted from `note` and, if clicked, immediately validates and
/// dispatches the target URL through `opener` via [`open_url_with`].
pub fn render_note_link_pills_with_opener<F>(
    ui: &mut Ui<'_>,
    palette: &Palette,
    id_scope: impl Hash,
    note: Option<&str>,
    on_selected_card: bool,
    disabled: bool,
    opener: F,
) -> (NoteLinkPillsResult, Option<Result<String, NoteLinkError>>)
where
    F: FnOnce(&str) -> Result<(), String>,
{
    let urls = extract_note_urls_from_opt(note);
    let result = render_note_link_pills_with_palette(
        ui,
        palette,
        id_scope,
        &urls,
        on_selected_card,
        disabled,
    );
    let launch_outcome = result
        .clicked_url
        .as_deref()
        .map(|url| open_url_with(url, opener));
    (result, launch_outcome)
}

fn note_link_pill_button(
    ui: &mut Ui<'_>,
    visual: NoteLinkPillVisual,
    full_url: &str,
    compact_label: &str,
    disabled: bool,
) -> (bool, Response) {
    const LEFT_PAD: f32 = 7.0;
    const RIGHT_PAD: f32 = 6.0;
    const LINK_ICON_W: f32 = 11.0;
    const ARROW_ICON_W: f32 = 10.0;
    const INNER_GAP: f32 = 4.0;

    let width = estimate_pill_width(
        compact_label,
        LEFT_PAD + LINK_ICON_W + INNER_GAP + INNER_GAP + ARROW_ICON_W + RIGHT_PAD,
        64.0,
    )
    .min(NOTE_LINK_PILL_MAX_WIDTH);

    let label_owned = compact_label.to_string();
    let aria_label = format!("打开链接：{compact_label}");

    let resp = focusable_button_canvas(ui, width, NOTE_LINK_PILL_HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Link)
        .aria_label(&aria_label)
        .aria_value(full_url)
        .rounded(999)
        .paint(move |p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { width };
            let h = if raw_h > 1.0 {
                raw_h
            } else {
                NOTE_LINK_PILL_HEIGHT
            };
            let hovered = !disabled && p.response().hovered();
            let pressed = !disabled && p.response().pressed();
            let radius = h / 2.0;

            let border = if hovered || pressed {
                visual.hover_border
            } else {
                visual.border
            };
            let fill = if pressed {
                visual.pressed_bg
            } else if hovered {
                visual.hover_bg
            } else {
                visual.bg
            };

            p.rounded(Rect::new(0.0, 0.0, w, h), radius, border);
            p.rounded(
                Rect::new(1.0, 1.0, (w - 2.0).max(0.0), (h - 2.0).max(0.0)),
                (radius - 1.0).max(0.0),
                fill,
            );

            let icon_y = (h - LINK_ICON_W) / 2.0;
            paint_chain_link_icon(
                p,
                Rect::new(LEFT_PAD, icon_y, LINK_ICON_W, LINK_ICON_W),
                visual.icon_fg,
            );

            let font = Font::ui(11.5).weight(FontWeight::MEDIUM);
            let text_x = LEFT_PAD + LINK_ICON_W + INNER_GAP;
            let arrow_x = (w - RIGHT_PAD - ARROW_ICON_W).max(text_x + 8.0);
            let text_budget = (arrow_x - INNER_GAP - text_x).max(8.0);
            let shown = fit_text_with_ellipsis(p, font, &label_owned, text_budget);
            let text_y = ((h - 13.5) / 2.0).max(1.0);
            p.text(font, (text_x, text_y), &shown, visual.fg);

            let arrow_y = (h - ARROW_ICON_W) / 2.0;
            p.icon(
                IconName::ArrowUpRight,
                Rect::new(arrow_x, arrow_y, ARROW_ICON_W, ARROW_ICON_W),
                visual.arrow_fg,
            );
        });

    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    let tip = format!("在默认浏览器中打开：{full_url}");
    ui.tooltip(&resp, &tip);
    (canvas_activated(ui, &resp, disabled), resp)
}

/// Interactive note indicator icon button (`20×20`) for task rows that toggles inline full-note
/// expansion without forcing selection or opening the right-hand inspector.
///
/// Returns `(toggled, response)` so task rows can both toggle [`ExpandedNotesState`] and exclude
/// this button's bounds from drag-and-drop initiation.
pub fn note_expand_toggle_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    task_id: Uuid,
    has_note: bool,
    expanded: bool,
    selected: bool,
    disabled: bool,
) -> (bool, Response) {
    const SIZE: f32 = 20.0;
    let interactive = has_note && !disabled;
    let aria_label = if expanded {
        "收起行内备注"
    } else {
        "展开行内备注"
    };
    let aria_value = if !has_note {
        "无备注"
    } else if expanded {
        "已展开"
    } else {
        "已收起"
    };

    let resp = ui.key(("note_expand_toggle", task_id), |ui| {
        focusable_button_canvas(ui, SIZE, SIZE, &[Key::Space, Key::Enter])
            .aria_role(Role::Button)
            .aria_label(aria_label)
            .aria_value(aria_value)
            .rounded(5)
            .paint(move |p| {
                let hovered = interactive && p.response().hovered();
                let pressed = interactive && p.response().pressed();
                if expanded {
                    let bg = if pressed {
                        palette.toolbar_active_fg.alpha(0.24)
                    } else if hovered {
                        palette.toolbar_active_fg.alpha(0.18)
                    } else {
                        palette.toolbar_active_bg
                    };
                    p.rounded(Rect::new(0.0, 0.0, SIZE, SIZE), 5.0, bg);
                } else if pressed {
                    p.rounded(
                        Rect::new(0.0, 0.0, SIZE, SIZE),
                        5.0,
                        palette.toolbar_active_fg.alpha(0.18),
                    );
                } else if hovered {
                    p.rounded(
                        Rect::new(0.0, 0.0, SIZE, SIZE),
                        5.0,
                        palette.toolbar_active_fg.alpha(0.11),
                    );
                }

                let icon_color = if !has_note {
                    palette.selected_placeholder_fg
                } else if expanded || hovered {
                    palette.toolbar_active_fg
                } else if selected {
                    palette.selected_meta_fg
                } else {
                    palette.text_secondary
                };
                p.icon(
                    IconName::FileText,
                    Rect::new(3.0, 3.0, 14.0, 14.0),
                    icon_color,
                );
            })
    });

    if interactive && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    if has_note {
        ui.tooltip(
            &resp,
            if expanded {
                "收起行内备注阅读卡片"
            } else {
                "点击原地展开完整备注"
            },
        );
    }
    (canvas_activated(ui, &resp, !interactive), resp)
}

/// User interaction emitted by [`render_inline_expanded_note_card`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpandedNoteCardAction {
    /// User clicked a validated `http://` / `https://` hyperlink capsule in the card footer.
    OpenUrl(String),
    /// User clicked the top-right「收起」control.
    Collapse(Uuid),
    /// User clicked the top-right「编辑」control.
    EditNote(Uuid),
}

/// Result returned by [`render_inline_expanded_note_card`] and
/// [`render_inline_expanded_note_card_with_palette`].
#[derive(Debug)]
pub struct ExpandedNoteCardResult {
    /// Emitted action this frame (`OpenUrl`, `Collapse`, or `EditNote`), if any.
    pub action: Option<ExpandedNoteCardAction>,
    /// Outer expanded note card [`Response`].
    pub card_response: Response,
    /// Interactive child control [`Response`]s (edit, collapse, and link pills).
    pub control_responses: Vec<Response>,
    /// Number of rendered lines from the note body.
    pub line_count: usize,
    /// Number of unique valid URLs rendered as clickable pills in the footer.
    pub link_count: usize,
}

/// Renders a softly rounded, indented multiline note reading card with top-right compact
/// 「编辑 / 收起」 controls and a bottom clickable hyperlink capsule row, deriving [`Palette`]
/// from the active CPUI theme.
pub fn render_inline_expanded_note_card(
    ui: &mut Ui<'_>,
    task_id: Uuid,
    note: &str,
    selected: bool,
) -> ExpandedNoteCardResult {
    let palette = Palette::from_theme(&ui.theme());
    render_inline_expanded_note_card_with_palette(
        ui,
        &palette,
        task_id,
        note,
        selected,
        DEFAULT_EXPANDED_NOTE_INDENT,
        false,
    )
}

/// Renders [`render_inline_expanded_note_card`] reusing an already resolved [`Palette`], custom
/// left indentation `indent_px`, and `disabled` flag (e.g. while dragging).
pub fn render_inline_expanded_note_card_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    task_id: Uuid,
    note: &str,
    selected: bool,
    indent_px: f32,
    disabled: bool,
) -> ExpandedNoteCardResult {
    let surface = resolve_expanded_card_surface(palette, selected);
    let urls = extract_note_urls(note);
    let lines = prepare_note_display_lines(note);
    let visible_lines = lines.len().min(MAX_INLINE_NOTE_PREVIEW_LINES);
    let hidden_lines = lines.len().saturating_sub(visible_lines);

    let mut action: Option<ExpandedNoteCardAction> = None;
    let mut control_responses = Vec::with_capacity(2 + urls.len());

    let card_response = ui.key(("expanded_note_card", task_id), |ui| {
        ui.column()
            .w_fill()
            .pl(indent_px.max(0.0))
            .pr(4)
            .pt(4)
            .pb(2)
            .children(|ui| {
                let (_, card_resp) = ui
                    .column()
                    .w_fill()
                    .px(10)
                    .py(8)
                    .gap(6)
                    .bg(surface.bg)
                    .border(1, surface.border)
                    .rounded(7)
                    .children_with_response(|ui| {
                        // Header row: left icon + label + optional link count; right Edit / Collapse
                        ui.row()
                            .w_fill()
                            .justify_between()
                            .items_center()
                            .gap(8)
                            .children(|ui| {
                                ui.row().gap(5).items_center().children(|ui| {
                                    ui.canvas(12, 12).paint(move |p| {
                                        p.rounded(
                                            Rect::new(0.0, 1.0, 2.5, 10.0),
                                            1.25,
                                            surface.accent_bar,
                                        );
                                        p.icon(
                                            IconName::FileText,
                                            Rect::new(3.5, 1.0, 9.5, 9.5),
                                            surface.header_fg,
                                        );
                                    });
                                    ui.text("备注")
                                        .text_size(11)
                                        .font_semibold()
                                        .text_color(surface.header_fg);
                                    if !urls.is_empty() {
                                        ui.text(format!("· {} 个链接", urls.len()))
                                            .text_size(11)
                                            .text_color(palette.toolbar_active_fg);
                                    }
                                });

                                ui.row().gap(4).items_center().children(|ui| {
                                    let (edit_clicked, edit_resp) = compact_card_action_button(
                                        ui,
                                        palette,
                                        "编辑",
                                        "编辑备注",
                                        "进入备注编辑模式",
                                        CardActionIcon::Edit,
                                        disabled,
                                    );
                                    if edit_clicked && action.is_none() {
                                        action = Some(ExpandedNoteCardAction::EditNote(task_id));
                                    }
                                    control_responses.push(edit_resp);

                                    let (collapse_clicked, collapse_resp) =
                                        compact_card_action_button(
                                            ui,
                                            palette,
                                            "收起",
                                            "收起备注",
                                            "收起行内备注卡片",
                                            CardActionIcon::Collapse,
                                            disabled,
                                        );
                                    if collapse_clicked && action.is_none() {
                                        action = Some(ExpandedNoteCardAction::Collapse(task_id));
                                    }
                                    control_responses.push(collapse_resp);
                                });
                            });

                        // Body: multiline note reading area
                        ui.column().w_fill().gap(3).children(|ui| {
                            if lines.is_empty() {
                                ui.text("暂无备注内容")
                                    .w_fill()
                                    .text_size(12)
                                    .text_color(surface.muted_fg);
                            } else {
                                for line in &lines[..visible_lines] {
                                    if line.is_empty() {
                                        ui.canvas(1, 4).paint(|_| {});
                                    } else {
                                        ui.text(line)
                                            .w_fill()
                                            .text_size(12)
                                            .text_color(surface.body_fg);
                                    }
                                }
                                if hidden_lines > 0 {
                                    ui.text(format!(
                                        "… 还有 {hidden_lines} 行，点击右上角「编辑」查看完整内容"
                                    ))
                                    .w_fill()
                                    .text_size(11)
                                    .text_color(surface.muted_fg);
                                }
                            }
                        });

                        // Footer: clickable URL link pills (zero nodes if note has no URLs)
                        if !urls.is_empty() {
                            ui.row().w_fill().h(1).bg(surface.divider);
                            let pills = render_note_link_pills_with_palette(
                                ui,
                                palette,
                                ("expanded_card_links", task_id),
                                &urls,
                                selected,
                                disabled,
                            );
                            if let Some(url) = pills.clicked_url
                                && action.is_none()
                            {
                                action = Some(ExpandedNoteCardAction::OpenUrl(url));
                            }
                            control_responses.extend(pills.responses);
                        }
                    });
                card_resp
            })
    });

    ExpandedNoteCardResult {
        action,
        card_response,
        control_responses,
        line_count: visible_lines,
        link_count: urls.len(),
    }
}

/// Convenience variant of [`render_inline_expanded_note_card_with_palette`] that automatically
/// validates and dispatches clicked links via `opener` (`open_url_with`).
#[allow(clippy::too_many_arguments)]
pub fn render_inline_expanded_note_card_with_opener<F>(
    ui: &mut Ui<'_>,
    palette: &Palette,
    task_id: Uuid,
    note: &str,
    selected: bool,
    indent_px: f32,
    disabled: bool,
    opener: F,
) -> (
    ExpandedNoteCardResult,
    Option<Result<String, NoteLinkError>>,
)
where
    F: FnOnce(&str) -> Result<(), String>,
{
    let result = render_inline_expanded_note_card_with_palette(
        ui, palette, task_id, note, selected, indent_px, disabled,
    );
    let launch_outcome = match &result.action {
        Some(ExpandedNoteCardAction::OpenUrl(url)) => Some(open_url_with(url, opener)),
        _ => None,
    };
    (result, launch_outcome)
}

#[derive(Debug, Clone, Copy)]
enum CardActionIcon {
    Edit,
    Collapse,
}

fn compact_card_action_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    label: &str,
    aria_label: &str,
    tooltip: &str,
    icon_kind: CardActionIcon,
    disabled: bool,
) -> (bool, Response) {
    const HEIGHT: f32 = 20.0;
    const WIDTH: f32 = 46.0;
    let label_owned = label.to_string();
    let fg_rest = palette.text_secondary;
    let fg_hover = palette.toolbar_active_fg;
    let hover_bg = palette.toolbar_active_fg.alpha(0.11);
    let pressed_bg = palette.toolbar_active_fg.alpha(0.20);

    let resp = focusable_button_canvas(ui, WIDTH, HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .rounded(4)
        .paint(move |p| {
            let hovered = !disabled && p.response().hovered();
            let pressed = !disabled && p.response().pressed();
            if pressed {
                p.rounded(Rect::new(0.0, 0.0, WIDTH, HEIGHT), 4.0, pressed_bg);
            } else if hovered {
                p.rounded(Rect::new(0.0, 0.0, WIDTH, HEIGHT), 4.0, hover_bg);
            }

            let fg = if disabled {
                palette.toolbar_icon_muted
            } else if hovered || pressed {
                fg_hover
            } else {
                fg_rest
            };

            match icon_kind {
                CardActionIcon::Edit => {
                    p.icon(IconName::Edit, Rect::new(5.0, 4.5, 10.5, 10.5), fg);
                }
                CardActionIcon::Collapse => {
                    paint_chevron_up_icon(p, Rect::new(5.0, 5.0, 10.0, 10.0), fg);
                }
            }

            let font = Font::ui(11.0).weight(FontWeight::MEDIUM);
            p.text(font, (18.0, 3.5), &label_owned, fg);
        });

    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    (canvas_activated(ui, &resp, disabled), resp)
}

fn prepare_note_display_lines(note: &str) -> Vec<String> {
    let mut raw_lines: Vec<String> = note
        .split('\n')
        .map(|line| line.trim_end_matches('\r').to_string())
        .collect();
    while raw_lines.first().is_some_and(|l| l.trim().is_empty()) {
        raw_lines.remove(0);
    }
    while raw_lines.last().is_some_and(|l| l.trim().is_empty()) {
        raw_lines.pop();
    }
    raw_lines
}

// ---------------------------------------------------------------------------
// 7. Crisp Vector Helpers & Text Fitting
// ---------------------------------------------------------------------------

fn paint_chain_link_icon(p: &mut Painter<'_>, rect: Rect, color: Color) {
    let r = (rect.w.min(rect.h) * 0.22).clamp(1.8, 3.0);
    let stroke = (rect.w * 0.12).clamp(1.1, 1.6);
    let c1 = (rect.x + rect.w * 0.34, rect.y + rect.h * 0.66);
    let c2 = (rect.x + rect.w * 0.66, rect.y + rect.h * 0.34);
    p.circle(c1, r, stroke, color);
    p.circle(c2, r, stroke, color);
    p.line(
        (rect.x + rect.w * 0.40, rect.y + rect.h * 0.60),
        (rect.x + rect.w * 0.60, rect.y + rect.h * 0.40),
        stroke,
        color,
    );
}

fn paint_chevron_up_icon(p: &mut Painter<'_>, rect: Rect, color: Color) {
    let stroke = 1.4;
    let left = (rect.x + rect.w * 0.18, rect.y + rect.h * 0.64);
    let apex = (rect.x + rect.w * 0.50, rect.y + rect.h * 0.32);
    let right = (rect.x + rect.w * 0.82, rect.y + rect.h * 0.64);
    p.line(left, apex, stroke, color);
    p.line(apex, right, stroke, color);
}

fn estimate_pill_width(label: &str, chrome_px: f32, min_width: f32) -> f32 {
    let text_w: f32 = label
        .chars()
        .map(|ch| {
            if ch.is_ascii_whitespace() {
                3.8
            } else if ch.is_ascii() {
                6.8
            } else {
                12.0
            }
        })
        .sum();
    (chrome_px + text_w + 4.0).ceil().max(min_width)
}

fn fit_text_with_ellipsis(p: &Painter<'_>, font: Font, text: &str, max_width: f32) -> String {
    if p.measure(font, text) <= max_width {
        return text.to_string();
    }
    const ELLIPSIS: &str = "…";
    let ellipsis_w = p.measure(font, ELLIPSIS);
    let budget = (max_width - ellipsis_w).max(0.0);
    let mut end = 0;
    for (idx, ch) in text.char_indices() {
        let next_end = idx + ch.len_utf8();
        if p.measure(font, &text[..next_end]) <= budget {
            end = next_end;
        } else {
            break;
        }
    }
    if end == 0 {
        ELLIPSIS.to_string()
    } else {
        format!("{}{ELLIPSIS}", &text[..end])
    }
}

// ---------------------------------------------------------------------------
// 8. Unit & CPUI Offscreen Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashSet;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use cpui::accesskit::Role;
    use cpui::{App, Context, Offscreen, Theme, Ui};
    use fovea_core::{
        DEFAULT_DUE_SOON_DAYS, EffectiveTaskAttributes, OrderMode, Task, TaskAvailability,
        TaskItemView, UtcTimestamp,
    };
    use uuid::Uuid;

    use super::{
        DEFAULT_EXPANDED_NOTE_INDENT, ExpandedNoteCardAction, ExpandedNotesState,
        MAX_INLINE_NOTE_PREVIEW_LINES, MAX_SAFE_URL_BYTES, NoteLinkError, extract_note_urls,
        extract_note_urls_from_opt, format_compact_url_label, note_expand_toggle_button,
        note_has_urls, open_url_with, render_inline_expanded_note_card_with_opener,
        render_inline_expanded_note_card_with_palette, render_note_link_pills,
        render_note_link_pills_with_opener, resolve_note_link_pill_visual, validate_safe_http_url,
    };
    use crate::theme::{Palette, fovea_dark_theme, fovea_light_theme};

    fn sample_task_item(id: Uuid, title: &str, note: Option<&str>) -> TaskItemView {
        let ts: UtcTimestamp = "2026-12-08T05:00:00.000Z"
            .parse()
            .expect("valid sample timestamp");
        TaskItemView {
            task: Task {
                id,
                title: title.to_string(),
                note: note.map(str::to_string),
                project_id: None,
                parent_task_id: None,
                order_mode: OrderMode::Parallel,
                sort_key: "a0".to_string(),
                defer_at: None,
                planned_at: None,
                due_at: None,
                flagged: false,
                estimated_minutes: None,
                repeat_rule: None,
                notification_offsets_json: None,
                completed_at: None,
                dropped_at: None,
                created_at: ts.clone(),
                modified_at: ts,
                deleted_at: None,
            },
            project_title: None,
            project_type: None,
            project_status: None,
            has_closed_ancestor: false,
            tags: Vec::new(),
            effective: EffectiveTaskAttributes::default(),
            due_soon_days: DEFAULT_DUE_SOON_DAYS,
            availability: TaskAvailability::Available,
            block_reason: None,
            is_next_action: true,
            subtask_count: 0,
            completed_subtask_count: 0,
            depth: 0,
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

    fn find_node_bounds(ctx: &Context, role: Role, label: &str) -> Option<cpui::accesskit::Rect> {
        let update = ctx.accessibility();
        update.nodes.iter().find_map(|(_, node)| {
            let matches = node.label() == Some(label) || node.value() == Some(label);
            (node.role() == role && matches)
                .then(|| node.bounds())
                .flatten()
        })
    }

    fn click_point<A: App>(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut A,
        pt: (f32, f32),
        t: Instant,
    ) {
        ctx.input.pointer = Some(pt);
        ctx.input.time = Some(t);
        let _ = ctx.frame(target, app);

        ctx.input.pointer = Some(pt);
        ctx.input.down = true;
        ctx.input.pressed = true;
        ctx.input.time = Some(t + Duration::from_millis(16));
        let _ = ctx.frame(target, app);

        ctx.input.pointer = Some(pt);
        ctx.input.down = false;
        ctx.input.released = true;
        ctx.input.time = Some(t + Duration::from_millis(32));
        let _ = ctx.frame(target, app);
    }

    fn click_node<A: App>(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut A,
        role: Role,
        label: &str,
        t: Instant,
    ) {
        let bounds = find_node_bounds(ctx, role, label)
            .unwrap_or_else(|| panic!("expected {role:?} node with label '{label}'"));
        let cx = ((bounds.x0 + bounds.x1) * 0.5) as f32;
        let cy = ((bounds.y0 + bounds.y1) * 0.5) as f32;
        click_point(ctx, target, app, (cx, cy), t);
    }

    // -----------------------------------------------------------------------
    // Pure Logic Unit Tests
    // -----------------------------------------------------------------------

    #[test]
    fn extract_note_urls_mixed_cjk_english_and_trailing_punctuation() {
        let note = concat!(
            "参考官网 https://www.omnigroup.com/omnifocus/，详见文档。\n",
            "无空格中文直连https://docs.rs/cpui/latest/cpui/；",
            "附带标点：https://example.com/a! https://example.com/b? ",
            "\"https://example.com/c\", 'https://example.com/d'; ",
            "<https://example.com/e> [https://example.com/f]: ",
            "「https://example.com/g」【https://example.com/h】《https://example.com/i》",
            "“https://example.com/j”‘https://example.com/k’（https://example.com/l）。"
        );
        let urls = extract_note_urls(note);
        assert_eq!(
            urls,
            vec![
                "https://www.omnigroup.com/omnifocus/",
                "https://docs.rs/cpui/latest/cpui/",
                "https://example.com/a",
                "https://example.com/b",
                "https://example.com/c",
                "https://example.com/d",
                "https://example.com/e",
                "https://example.com/f",
                "https://example.com/g",
                "https://example.com/h",
                "https://example.com/i",
                "https://example.com/j",
                "https://example.com/k",
                "https://example.com/l",
            ]
        );
    }

    #[test]
    fn extract_note_urls_preserves_balanced_parentheses_and_markdown_links() {
        let note = concat!(
            "维基百科：https://en.wikipedia.org/wiki/GTD_(methodology)（重点阅读）\n",
            "(详见 https://en.wikipedia.org/wiki/Rust_(programming_language)).\n",
            "Markdown 写法：[书籍](https://en.wikipedia.org/wiki/Getting_Things_Done_(book))\n",
            "嵌套括号：https://example.com/a_(b_(c))，本地 IPv6：http://[::1]:8080/health。"
        );
        let urls = extract_note_urls(note);
        assert_eq!(
            urls,
            vec![
                "https://en.wikipedia.org/wiki/GTD_(methodology)",
                "https://en.wikipedia.org/wiki/Rust_(programming_language)",
                "https://en.wikipedia.org/wiki/Getting_Things_Done_(book)",
                "https://example.com/a_(b_(c))",
                "http://[::1]:8080/health",
            ]
        );
    }

    #[test]
    fn extract_note_urls_deduplicates_preserving_first_seen_order() {
        let note = "先看 https://doi.org/10.1000/182，再看 https://rust-lang.org/，回头复读 https://doi.org/10.1000/182。";
        let urls = extract_note_urls(note);
        assert_eq!(
            urls,
            vec!["https://doi.org/10.1000/182", "https://rust-lang.org/"]
        );
        assert_eq!(extract_note_urls_from_opt(None), Vec::<String>::new());
        assert!(!note_has_urls(None));
        assert!(!note_has_urls(Some("纯文字备注，不含任何链接")));
        assert!(note_has_urls(Some(note)));
    }

    #[test]
    fn extract_note_urls_ignores_unsafe_schemes_and_malformed_candidates() {
        let note = concat!(
            "本地文件 file:///C:/Windows/System32/cmd.exe ",
            "脚本 javascript:alert(1) ",
            "邮件 mailto:dev@example.com ",
            "FTP ftp://files.example.com/a.zip ",
            "拼接伪装 myhttp://evil.example.com ",
            "空主机 https:// http:///path https://..."
        );
        assert!(extract_note_urls(note).is_empty());
    }

    #[test]
    fn format_compact_url_label_strips_prefix_and_summarizes_long_paths() {
        assert_eq!(
            format_compact_url_label("https://www.omnigroup.com/omnifocus/", 32),
            "omnigroup.com/omnifocus"
        );
        assert_eq!(
            format_compact_url_label("http://www.example.com/", 32),
            "example.com"
        );
        // `www.com` has no second dot after `www.`, so it must stay intact.
        assert_eq!(
            format_compact_url_label("https://www.com/docs", 32),
            "www.com/docs"
        );

        let long_url =
            "https://github.com/fovea-org/fovea/blob/main/crates/fovea-app/src/note_links.rs";
        let compact = format_compact_url_label(long_url, 34);
        assert!(compact.chars().count() <= 34, "got '{compact}'");
        assert!(compact.starts_with("github.com/"), "got '{compact}'");
        assert!(compact.contains('…'), "got '{compact}'");
        assert!(compact.ends_with("note_links.rs"), "got '{compact}'");

        // CJK UTF-8 path safety and extreme small limits.
        let cjk_url = "https://zh.wikipedia.org/wiki/时间管理与个人效率方法论总结页面";
        let cjk_compact = format_compact_url_label(cjk_url, 26);
        assert!(cjk_compact.chars().count() <= 26);
        assert!(cjk_compact.starts_with("zh.wikipedia.org"));
        assert_eq!(format_compact_url_label(long_url, 0), "");
        assert_eq!(format_compact_url_label(long_url, 1), "…");
    }

    #[test]
    fn validate_safe_http_url_rejects_malicious_and_malformed_inputs() {
        assert_eq!(validate_safe_http_url(""), Err(NoteLinkError::EmptyUrl));
        assert_eq!(validate_safe_http_url("   "), Err(NoteLinkError::EmptyUrl));

        for bad_scheme in [
            "file:///C:/Windows/System32/cmd.exe",
            "javascript:alert(1)",
            "JAVASCRIPT:void(0)",
            "data:text/html,<script>alert(1)</script>",
            "mailto:user@example.com",
            "ftp://example.com/archive.tar.gz",
            "ms-msdt:/id PCWDiagnostic",
            "cmd.exe /c calc",
            "C:\\Windows\\notepad.exe",
            "\\\\server\\share\\payload.exe",
            "omnigroup.com/omnifocus",
        ] {
            assert_eq!(
                validate_safe_http_url(bad_scheme),
                Err(NoteLinkError::UnsupportedScheme),
                "expected UnsupportedScheme for '{bad_scheme}'"
            );
        }

        for bad_chars in [
            "https://example.com\ncalc.exe",
            "https://example.com\r\nX-Inject: 1",
            "https://example.com\0/evil",
            "https://example.com/\tpath",
            "https://example.com/a b",
            "https://example.com/\"quote",
            "https://example.com/<tag>",
            "https://example.com\\..\\cmd.exe",
        ] {
            assert_eq!(
                validate_safe_http_url(bad_chars),
                Err(NoteLinkError::IllegalCharacters),
                "expected IllegalCharacters for '{bad_chars:?}'"
            );
        }

        for bad_host in [
            "https://",
            "http:///only-path",
            "https://?query=1",
            "https://#frag",
            "https://:8080/a",
            "https://example.com:0/a",
            "https://example.com:99999/a",
            "https://example.com:abc/a",
            "https://.example.com",
            "https://example..com",
            "https://-bad.example.com",
            "https://omnigroup.com@evil.com/login",
            "http://[::1",
            "http://[]/api",
        ] {
            assert_eq!(
                validate_safe_http_url(bad_host),
                Err(NoteLinkError::InvalidHost),
                "expected InvalidHost for '{bad_host}'"
            );
        }

        let too_long = format!("https://example.com/{}", "a".repeat(MAX_SAFE_URL_BYTES));
        assert_eq!(
            validate_safe_http_url(&too_long),
            Err(NoteLinkError::TooLong)
        );
    }

    #[test]
    fn validate_safe_http_url_accepts_valid_urls_and_normalizes_scheme() {
        assert_eq!(
            validate_safe_http_url("https://www.omnigroup.com/omnifocus/"),
            Ok("https://www.omnigroup.com/omnifocus/".to_string())
        );
        assert_eq!(
            validate_safe_http_url("HTTPS://Example.COM/Path?a=1&b=2#top"),
            Ok("https://Example.COM/Path?a=1&b=2#top".to_string())
        );
        assert_eq!(
            validate_safe_http_url("HTTP://localhost:8080/health"),
            Ok("http://localhost:8080/health".to_string())
        );
        assert_eq!(
            validate_safe_http_url("http://[::1]:3000/api"),
            Ok("http://[::1]:3000/api".to_string())
        );
        assert_eq!(
            validate_safe_http_url("https://zh.wikipedia.org/wiki/时间管理"),
            Ok("https://zh.wikipedia.org/wiki/时间管理".to_string())
        );
    }

    #[test]
    fn open_url_with_invokes_mock_opener_only_for_safe_urls() {
        let mut launched = Vec::new();
        let ok = open_url_with("https://www.omnigroup.com/omnifocus/", |url| {
            launched.push(url.to_string());
            Ok(())
        });
        assert_eq!(ok, Ok("https://www.omnigroup.com/omnifocus/".to_string()));
        assert_eq!(launched, vec!["https://www.omnigroup.com/omnifocus/"]);

        // Unsafe URLs must fail BEFORE invoking the opener callback.
        let mut called_for_unsafe = false;
        let err = open_url_with("javascript:alert(1)", |_| {
            called_for_unsafe = true;
            Ok(())
        });
        assert_eq!(err, Err(NoteLinkError::UnsupportedScheme));
        assert!(!called_for_unsafe);

        let err_file = open_url_with("file:///C:/Windows/win.ini", |_| {
            called_for_unsafe = true;
            Ok(())
        });
        assert_eq!(err_file, Err(NoteLinkError::UnsupportedScheme));
        assert!(!called_for_unsafe);

        // Launcher failures propagate cleanly as `NoteLinkError::LaunchFailed`.
        let launch_err = open_url_with("https://example.com", |_| Err("模拟启动失败".to_string()));
        assert_eq!(
            launch_err,
            Err(NoteLinkError::LaunchFailed("模拟启动失败".to_string()))
        );
    }

    #[test]
    fn expanded_notes_state_toggle_collapse_clear_and_retain_valid() {
        let id_a = Uuid::new_v4();
        let id_b = Uuid::new_v4();
        let id_c = Uuid::new_v4();
        let mut state = ExpandedNotesState::new();

        assert!(state.is_empty());
        assert_eq!(state.len(), 0);
        assert!(!state.is_expanded(id_a));

        assert!(state.toggle(id_a));
        assert!(state.is_expanded(id_a));
        assert!(!state.toggle(id_a));
        assert!(!state.is_expanded(id_a));

        assert!(state.expand(id_a));
        assert!(!state.expand(id_a));
        assert!(state.expand(id_b));
        assert!(state.expand(id_c));
        assert_eq!(state.len(), 3);

        assert!(state.collapse(id_b));
        assert!(!state.collapse(id_b));
        assert_eq!(state.len(), 2);

        // `retain_valid` drops removed tasks.
        let valid: HashSet<Uuid> = [id_a].into_iter().collect();
        state.retain_valid(&valid);
        assert!(state.is_expanded(id_a));
        assert!(!state.is_expanded(id_c));
        assert_eq!(state.len(), 1);

        // `retain_with_notes` keeps only tasks that still carry non-empty notes.
        let _ = state.expand(id_b);
        let items = vec![
            sample_task_item(id_a, "有备注任务", Some("保留此备注")),
            sample_task_item(id_b, "已清空备注任务", Some("   \n  ")),
        ];
        state.retain_with_notes(&items);
        assert!(state.is_expanded(id_a));
        assert!(!state.is_expanded(id_b));

        state.clear();
        assert!(state.is_empty());
    }

    #[test]
    fn resolve_note_link_pill_visual_adapts_light_dark_and_selected_surfaces() {
        let light = Palette::for_dark_mode(false);
        let dark = Palette::for_dark_mode(true);

        let light_std = resolve_note_link_pill_visual(&light, false);
        let light_sel = resolve_note_link_pill_visual(&light, true);
        let dark_std = resolve_note_link_pill_visual(&dark, false);
        let dark_sel = resolve_note_link_pill_visual(&dark, true);

        assert_ne!(light_std.bg, dark_std.bg);
        assert_ne!(light_std.fg, dark_std.fg);
        assert_ne!(light_std.bg, light_sel.bg);
        assert_ne!(dark_std.bg, dark_sel.bg);
        assert_ne!(light_std.bg, light_std.hover_bg);
        assert_ne!(dark_std.bg, dark_std.hover_bg);
    }

    // -----------------------------------------------------------------------
    // CPUI Offscreen Interactive & Layout Tests
    // -----------------------------------------------------------------------

    struct PillsHarness {
        note: Option<String>,
        on_selected_card: bool,
        disabled: bool,
        opened_urls: Rc<RefCell<Vec<String>>>,
        last_link_count: usize,
    }

    impl App for PillsHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let palette = Palette::from_theme(&ui.theme());
            let opened = Rc::clone(&self.opened_urls);
            ui.column()
                .w_fill()
                .h_fill()
                .p(12)
                .bg(if self.on_selected_card {
                    palette.selected_card_bg
                } else {
                    palette.stage_bg
                })
                .children(|ui| {
                    let (res, _) = render_note_link_pills_with_opener(
                        ui,
                        &palette,
                        "pills_harness",
                        self.note.as_deref(),
                        self.on_selected_card,
                        self.disabled,
                        |url| {
                            opened.borrow_mut().push(url.to_string());
                            Ok(())
                        },
                    );
                    self.last_link_count = res.link_count;
                });
        }
    }

    #[test]
    fn offscreen_note_link_pills_click_triggers_mock_opener_without_real_browser() {
        let opened = Rc::new(RefCell::new(Vec::new()));
        let mut app = PillsHarness {
            note: Some(
                "参考官网 https://www.omnigroup.com/omnifocus/，以及维基 https://en.wikipedia.org/wiki/GTD_(methodology)。"
                    .to_string(),
            ),
            on_selected_card: false,
            disabled: false,
            opened_urls: Rc::clone(&opened),
            last_link_count: 0,
        };

        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(560.0, 220.0, 1.0).expect("offscreen init");
        settle_frames(&mut ctx, &mut target, &mut app);
        assert_eq!(app.last_link_count, 2);

        let t0 = Instant::now();
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Link,
            "打开链接：omnigroup.com/omnifocus",
            t0,
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Link,
            "https://en.wikipedia.org/wiki/GTD_(methodology)",
            t0 + Duration::from_millis(80),
        );

        assert_eq!(
            *opened.borrow(),
            vec![
                "https://www.omnigroup.com/omnifocus/".to_string(),
                "https://en.wikipedia.org/wiki/GTD_(methodology)".to_string(),
            ]
        );
    }

    #[test]
    fn offscreen_note_link_pills_empty_note_renders_zero_pills() {
        struct EmptyPillsHarness {
            link_count: usize,
            clicked: Option<String>,
        }
        impl App for EmptyPillsHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.column().w_fill().h_fill().p(12).children(|ui| {
                    let res = render_note_link_pills(ui, Some("纯文本备注，没有网址"));
                    self.link_count = res.link_count;
                    self.clicked = res.clicked_url;
                });
            }
        }

        let mut app = EmptyPillsHarness {
            link_count: 99,
            clicked: None,
        };
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(400.0, 140.0, 1.0).expect("offscreen init");
        settle_frames(&mut ctx, &mut target, &mut app);

        assert_eq!(app.link_count, 0);
        assert_eq!(app.clicked, None);
        let has_any_link_node = ctx
            .accessibility()
            .nodes
            .iter()
            .any(|(_, node)| node.role() == Role::Link);
        assert!(!has_any_link_node);
    }

    struct ExpandedRowHarness {
        task_id: Uuid,
        note: String,
        selected: bool,
        disabled: bool,
        expanded: ExpandedNotesState,
        opened_urls: Rc<RefCell<Vec<String>>>,
        edit_requests: Vec<Uuid>,
        last_line_count: usize,
        last_link_count: usize,
        last_card_rect: cpui::Rect,
    }

    impl App for ExpandedRowHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let palette = Palette::from_theme(&ui.theme());
            let task_id = self.task_id;
            let is_expanded = self.expanded.is_expanded(task_id);
            let has_note = !self.note.trim().is_empty();
            let opened = Rc::clone(&self.opened_urls);

            ui.column()
                .w_fill()
                .h_fill()
                .p(12)
                .gap(4)
                .bg(if self.selected {
                    palette.selected_card_bg
                } else {
                    palette.stage_bg
                })
                .children(|ui| {
                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .children(|ui| {
                            ui.text("评审 Q4 架构文档")
                                .text_size(14)
                                .font_medium()
                                .text_color(palette.text_primary);
                            let (toggled, _) = note_expand_toggle_button(
                                ui,
                                &palette,
                                task_id,
                                has_note,
                                is_expanded,
                                self.selected,
                                self.disabled,
                            );
                            if toggled {
                                self.expanded.toggle(task_id);
                            }
                        });

                    if self.expanded.is_expanded(task_id) {
                        let (res, _) = render_inline_expanded_note_card_with_opener(
                            ui,
                            &palette,
                            task_id,
                            &self.note,
                            self.selected,
                            DEFAULT_EXPANDED_NOTE_INDENT,
                            self.disabled,
                            |url| {
                                opened.borrow_mut().push(url.to_string());
                                Ok(())
                            },
                        );
                        self.last_line_count = res.line_count;
                        self.last_link_count = res.link_count;
                        self.last_card_rect = res.card_response.rect();
                        match res.action {
                            Some(ExpandedNoteCardAction::Collapse(id)) => {
                                self.expanded.collapse(id);
                            }
                            Some(ExpandedNoteCardAction::EditNote(id)) => {
                                self.edit_requests.push(id);
                            }
                            Some(ExpandedNoteCardAction::OpenUrl(_)) | None => {}
                        }
                    }
                });
        }
    }

    #[test]
    fn offscreen_note_expand_toggle_and_inline_card_actions() {
        let task_id = Uuid::new_v4();
        let opened = Rc::new(RefCell::new(Vec::new()));
        let mut app = ExpandedRowHarness {
            task_id,
            note: "第一行：核对设计规范。\n第二行：参考 https://www.omnigroup.com/omnifocus/，确认细节。".to_string(),
            selected: false,
            disabled: false,
            expanded: ExpandedNotesState::new(),
            opened_urls: Rc::clone(&opened),
            edit_requests: Vec::new(),
            last_line_count: 0,
            last_link_count: 0,
            last_card_rect: cpui::Rect::new(0.0, 0.0, 0.0, 0.0),
        };

        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(600.0, 360.0, 1.0).expect("offscreen init");
        settle_frames(&mut ctx, &mut target, &mut app);

        assert!(!app.expanded.is_expanded(task_id));
        assert!(find_node_bounds(&ctx, Role::Button, "收起备注").is_none());

        let t0 = Instant::now();
        // 1. Click note icon -> expands inline reading card without needing selection.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "展开行内备注",
            t0,
        );
        assert!(app.expanded.is_expanded(task_id));
        assert_eq!(app.last_line_count, 2);
        assert_eq!(app.last_link_count, 1);

        // 2. Click link pill inside expanded card -> triggers mock opener only.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Link,
            "打开链接：omnigroup.com/omnifocus",
            t0 + Duration::from_millis(70),
        );
        assert_eq!(
            *opened.borrow(),
            vec!["https://www.omnigroup.com/omnifocus/".to_string()]
        );

        // 3. Click「编辑」-> emits EditNote(task_id).
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "编辑备注",
            t0 + Duration::from_millis(140),
        );
        assert_eq!(app.edit_requests, vec![task_id]);

        // 4. Click「收起」-> collapses inline reading card cleanly.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "收起备注",
            t0 + Duration::from_millis(210),
        );
        assert!(!app.expanded.is_expanded(task_id));
        assert!(find_node_bounds(&ctx, Role::Button, "收起备注").is_none());
    }

    #[test]
    fn offscreen_inline_expanded_note_card_caps_long_notes_and_respects_disabled() {
        let task_id = Uuid::new_v4();
        let long_note = (1..=22)
            .map(|i| format!("第 {i} 行详细记录内容"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n链接：https://rust-lang.org/";

        let opened = Rc::new(RefCell::new(Vec::new()));
        let mut expanded = ExpandedNotesState::new();
        expanded.expand(task_id);

        let mut app = ExpandedRowHarness {
            task_id,
            note: long_note,
            selected: true,
            disabled: true,
            expanded,
            opened_urls: Rc::clone(&opened),
            edit_requests: Vec::new(),
            last_line_count: 0,
            last_link_count: 0,
            last_card_rect: cpui::Rect::new(0.0, 0.0, 0.0, 0.0),
        };

        let mut ctx = new_headless_context(fovea_dark_theme());
        let mut target = Offscreen::new(620.0, 560.0, 1.0).expect("offscreen init");
        settle_frames(&mut ctx, &mut target, &mut app);

        assert_eq!(app.last_line_count, MAX_INLINE_NOTE_PREVIEW_LINES);
        assert_eq!(app.last_link_count, 1);

        // Clicking controls while `disabled == true` (e.g. during drag) must be suppressed.
        let t0 = Instant::now();
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "收起备注",
            t0,
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Link,
            "打开链接：rust-lang.org",
            t0 + Duration::from_millis(60),
        );
        assert!(app.expanded.is_expanded(task_id));
        assert!(opened.borrow().is_empty());
    }

    #[test]
    fn offscreen_light_dark_themes_and_150_percent_dpi_layout() {
        let task_id = Uuid::new_v4();
        let note = concat!(
            "需求规格与性能基准：\n",
            "1. 参考官网 https://www.omnigroup.com/omnifocus/；\n",
            "2. 维基词条 https://en.wikipedia.org/wiki/GTD_(methodology)；\n",
            "3. 长路径源码 https://github.com/fovea-org/fovea/blob/main/crates/fovea-app/src/note_links.rs。"
        );

        for (label, theme, scale, selected) in [
            ("light-100-unselected", fovea_light_theme(), 1.0, false),
            ("dark-100-unselected", fovea_dark_theme(), 1.0, false),
            ("light-150-selected", fovea_light_theme(), 1.5, true),
            ("dark-150-selected", fovea_dark_theme(), 1.5, true),
        ] {
            let mut expanded = ExpandedNotesState::new();
            expanded.expand(task_id);
            let mut app = ExpandedRowHarness {
                task_id,
                note: note.to_string(),
                selected,
                disabled: false,
                expanded,
                opened_urls: Rc::new(RefCell::new(Vec::new())),
                edit_requests: Vec::new(),
                last_line_count: 0,
                last_link_count: 0,
                last_card_rect: cpui::Rect::new(0.0, 0.0, 0.0, 0.0),
            };

            let mut ctx = new_headless_context(theme);
            let mut target = Offscreen::new(540.0, 420.0, scale)
                .unwrap_or_else(|e| panic!("{label}: offscreen init failed: {e}"));
            settle_frames(&mut ctx, &mut target, &mut app);

            assert_eq!(app.last_link_count, 3, "{label}: expected 3 links");
            assert!(
                app.last_card_rect.w >= 400.0 && app.last_card_rect.h >= 90.0,
                "{label}: expanded card bounds unexpectedly small: {:?}",
                app.last_card_rect
            );
            assert!(
                app.last_card_rect.right() <= 540.5 && app.last_card_rect.bottom() <= 420.5,
                "{label}: expanded card overflowed viewport: {:?}",
                app.last_card_rect
            );

            for (role, node_label) in [
                (Role::Button, "编辑备注"),
                (Role::Button, "收起备注"),
                (Role::Link, "打开链接：omnigroup.com/omnifocus"),
                (
                    Role::Link,
                    "https://en.wikipedia.org/wiki/GTD_(methodology)",
                ),
                (
                    Role::Link,
                    "https://github.com/fovea-org/fovea/blob/main/crates/fovea-app/src/note_links.rs",
                ),
            ] {
                let bounds = find_node_bounds(&ctx, role, node_label)
                    .unwrap_or_else(|| panic!("{label}: missing node '{node_label}'"));
                let w = bounds.x1 - bounds.x0;
                let h = bounds.y1 - bounds.y0;
                assert!(
                    w >= 36.0 && h >= 18.0,
                    "{label}: node '{node_label}' too small: {bounds:?}"
                );
                assert!(
                    bounds.x0 >= 0.0
                        && bounds.y0 >= 0.0
                        && bounds.x1 <= 540.5
                        && bounds.y1 <= 420.5,
                    "{label}: node '{node_label}' exceeded viewport: {bounds:?}"
                );
            }
        }
    }

    #[test]
    fn offscreen_30_idle_frames_zero_repaint_steady_state() {
        struct SteadyStateHarness {
            task_id: Uuid,
            note: String,
            expanded: bool,
        }

        impl App for SteadyStateHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let palette = Palette::from_theme(&ui.theme());
                ui.column().w_fill().h_fill().p(12).gap(8).children(|ui| {
                    let _ = note_expand_toggle_button(
                        ui,
                        &palette,
                        self.task_id,
                        true,
                        self.expanded,
                        false,
                        false,
                    );
                    if self.expanded {
                        let _ = render_inline_expanded_note_card_with_palette(
                            ui,
                            &palette,
                            self.task_id,
                            &self.note,
                            false,
                            DEFAULT_EXPANDED_NOTE_INDENT,
                            false,
                        );
                    } else {
                        let _ = render_note_link_pills(ui, Some(&self.note));
                    }
                });
            }
        }

        let task_id = Uuid::new_v4();
        let note = "静态稳态检测：https://www.omnigroup.com/omnifocus/ 与 https://en.wikipedia.org/wiki/GTD_(methodology)\n第二行纯文本内容。".to_string();

        for (label, theme, expanded) in [
            ("light-pills-only", fovea_light_theme(), false),
            ("light-expanded-card", fovea_light_theme(), true),
            ("dark-expanded-card", fovea_dark_theme(), true),
        ] {
            let mut app = SteadyStateHarness {
                task_id,
                note: note.clone(),
                expanded,
            };
            // Real default motion (non-zero) catches any unintended continuous repaint loop!
            let mut ctx = Context::new(theme);
            let mut target = Offscreen::new(560.0, 360.0, 1.0).expect("offscreen init");
            let mut now = Instant::now();

            for _ in 0..4 {
                now += Duration::from_millis(16);
                ctx.input.time = Some(now);
                let out = ctx.frame(&mut target, &mut app);
                assert!(out.drawn);
                if !out.repaint {
                    break;
                }
            }

            for frame_idx in 0..30 {
                now += Duration::from_millis(16);
                ctx.input.time = Some(now);
                let out = ctx.frame(&mut target, &mut app);
                assert!(
                    !out.repaint,
                    "{label}: idle frame #{frame_idx} must maintain repaint == false"
                );
            }
        }
    }
}
