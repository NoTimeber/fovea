//! Unified focus, native CPUI [`ShadowEditor`] mirroring, Win32 same-frame pre/post-click
//! segmentation, clipboard forwarding, and minimized-close unconsumed input draining for every
//! editable text input in Fovea.
//!
//! CPUI 0.1.3 processes widgets strictly in declaration order within a build pass and aggregates
//! pointer/text events into a flat [`cpui::Input`] struct:
//! 1. When a pass carries edits typed *before* a pointer press outside the previously focused
//!    input `A`, any earlier focusable widget steals `ctx.focus` before `A` runs, any newly clicked
//!    input `B` would wrongly absorb `A`'s pending text (and corrupt `B`'s private caret), and any
//!    `Key::Cut`/`Key::Copy` meant for `A` would lose its clipboard output.
//! 2. When a pass carries edits *both before and after* a pointer press (e.g. type `a` in `A`,
//!    click `B`, type `b` in `B` within one frame), flat `cpui::Input` cannot separate `a` from `b`.
//! 3. When a user types trailing characters immediately followed by `SC_MINIMIZE` + `WM_CLOSE`,
//!    CPUI skips `App::ui` while minimized (`0×0`), leaving the queued trailing input unconsumed.
//!
//! Instead of hand-rolling grapheme clusters, Unicode BiDi navigation, or CJK line wrapping,
//! [`TextEditTracker`] drives CPUI 0.1.3's own [`cpui::Context`] + [`cpui::Offscreen`] inside a
//! lightweight per-field [`ShadowField`] matching each input's exact geometry, padding, font size,
//! scale factor, and multiline row count, paired with a per-thread Win32 `WH_GETMESSAGE` hook
//! (`#[cfg(windows)]`) that records ordered pre-click and post-click edit segments.

use std::collections::HashMap;
use std::time::Instant;

use cpui::{App, Context, Input, Key, Offscreen, Rect, Response, Theme, Ui};
use uuid::Uuid;

/// Stable logical identity for every editable text input in the Fovea desktop shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextFieldKey {
    Search,
    QuickCapture,
    OutlineEditor,
    StageProjectTitle(Uuid),
    StageProjectNote(Uuid),
    InspectorTaskTitle(Uuid),
    InspectorTaskDefer(Uuid),
    InspectorTaskDue(Uuid),
    InspectorTaskEstimate(Uuid),
    InspectorTaskNote(Uuid),
    InspectorTaskTagInput(Uuid),
    InspectorProjectTitle(Uuid),
    InspectorProjectDefer(Uuid),
    InspectorProjectDue(Uuid),
    InspectorProjectNote(Uuid),
}

/// Static CPUI `TextInput` / `Textarea` layout flags matching how each [`TextFieldKey`] is built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TextFieldSpec {
    small: bool,
    grouped: bool,
    multiline_rows: Option<u32>,
}

impl TextFieldKey {
    const fn spec(self) -> TextFieldSpec {
        match self {
            Self::Search => TextFieldSpec {
                small: true,
                grouped: true,
                multiline_rows: None,
            },
            Self::QuickCapture => TextFieldSpec {
                small: false,
                grouped: true,
                multiline_rows: None,
            },
            Self::OutlineEditor
            | Self::StageProjectTitle(_)
            | Self::InspectorTaskDefer(_)
            | Self::InspectorTaskDue(_)
            | Self::InspectorTaskEstimate(_)
            | Self::InspectorTaskTagInput(_)
            | Self::InspectorProjectDefer(_)
            | Self::InspectorProjectDue(_) => TextFieldSpec {
                small: true,
                grouped: false,
                multiline_rows: None,
            },
            Self::InspectorTaskTitle(_) | Self::InspectorProjectTitle(_) => TextFieldSpec {
                small: false,
                grouped: false,
                multiline_rows: None,
            },
            Self::StageProjectNote(_) => TextFieldSpec {
                small: false,
                grouped: false,
                multiline_rows: Some(2),
            },
            Self::InspectorTaskNote(_) | Self::InspectorProjectNote(_) => TextFieldSpec {
                small: false,
                grouped: false,
                multiline_rows: Some(3),
            },
        }
    }
}

/// Single ordered text-editing event captured by the Win32 `WH_GETMESSAGE` hook or test harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextEditEvent {
    /// Committed / typed / pasted text fragment.
    Text(String),
    /// Editing or navigation key with the `Shift` modifier active at press time.
    Key { key: Key, shift: bool },
}

/// Ordered input item captured for minimized-close draining (both edits and left-button clicks).
#[derive(Debug, Clone, PartialEq)]
pub enum CloseInputItem {
    /// Committed text or editing/navigation key.
    Edit(TextEditEvent),
    /// Left-button press (`WM_LBUTTONDOWN` / `WM_LBUTTONDBLCLK`) with client-area coordinates.
    /// When `is_logical` is `false`, `(x, y)` are physical pixels converted via `last_scale`.
    LeftClick {
        x: f32,
        y: f32,
        is_logical: bool,
        shift: bool,
    },
}

/// Ordered edit events observed during one frame, partitioned around the left-button press.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrameEditSegments {
    /// Edit events that arrived strictly *before* the left-button press (or all events when no
    /// left-button press occurred).
    pub pre_click: Vec<TextEditEvent>,
    /// True when `WM_LBUTTONDOWN` or `WM_LBUTTONDBLCLK` arrived during this frame.
    pub saw_click: bool,
    /// Edit events that arrived strictly *after* the left-button press.
    pub post_click: Vec<TextEditEvent>,
}

/// Relative arrival order of pointer press vs text/editing keys observed within one frame.
#[cfg(test)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FramePressInputOrder {
    /// Queued edits arrived strictly *before* the pointer press (`pre_click` only).
    #[default]
    EditsBeforePress,
    /// Pointer press arrived strictly *before* all text/editing input (`post_click` only).
    PressBeforeEdits,
}

/// Result returned by [`TextEditTracker::show`].
pub struct TrackedInputOutcome {
    pub response: Response,
    /// True if the field's real draft string changed on this pass (via CPUI or shadow editor).
    pub changed: bool,
    /// True if Enter submitted this single-line input (via CPUI or shadow editor).
    pub submitted: bool,
    /// True if this field held focus on the previous pass and no longer holds focus on this pass.
    pub blurred: bool,
    /// True if this field holds focus on this pass (`response.focused()` or clicked this pass).
    pub focused: bool,
}

#[derive(Debug, Default)]
struct ShadowStepOutcome {
    changed: bool,
    submitted: bool,
    clipboard: Option<String>,
}

/// Minimal single-widget [`cpui::App`] rendered inside a [`ShadowField`] to execute CPUI 0.1.3's
/// native `TextInput` / `Textarea` editor with identical wrapping, grapheme, BiDi, and clipboard
/// behavior.
struct ShadowApp {
    spec: TextFieldSpec,
    width: f32,
    text: String,
    request_focus: bool,
    changed: bool,
    submitted: bool,
    focused: bool,
}

impl App for ShadowApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        let mut el = if let Some(rows) = self.spec.multiline_rows {
            ui.textarea(&mut self.text).multiline(rows)
        } else {
            ui.text_input(&mut self.text)
        };
        if self.spec.small {
            el = el.small();
        }
        let resp = el.w(self.width).response();
        if std::mem::take(&mut self.request_focus) {
            ui.focus(&resp);
        }
        self.changed |= resp.changed();
        self.submitted |= resp.submitted();
        self.focused = resp.focused();
    }
}

/// Shared lazily created [`Offscreen`] canvas reused across all [`ShadowField`] instances so
/// switching focus between text inputs never reloads system fonts or reallocates pixel buffers.
struct ShadowTarget {
    offscreen: Offscreen,
    width: f32,
    height: f32,
    scale: f32,
}

impl ShadowTarget {
    fn ensure(
        slot: &mut Option<Self>,
        min_w: f32,
        min_h: f32,
        scale: f32,
    ) -> Option<&mut Offscreen> {
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let needs_recreate = match slot.as_ref() {
            Some(existing) => {
                existing.width < min_w
                    || existing.height < min_h
                    || (existing.scale - scale).abs() > 0.001
            }
            None => true,
        };
        if needs_recreate {
            let w = min_w.ceil().max(512.0);
            let h = min_h.ceil().max(256.0);
            let offscreen = Offscreen::new(w, h, scale).ok()?;
            *slot = Some(Self {
                offscreen,
                width: w,
                height: h,
                scale,
            });
        }
        slot.as_mut().map(|t| &mut t.offscreen)
    }
}

/// Per-field native CPUI shadow editor keeping exact caret, affinity, selection, wrap lines, and
/// scroll state in a lightweight private [`Context`].
struct ShadowField {
    ctx: Context,
    spec: TextFieldSpec,
    shadow_width: f32,
    shadow_height: f32,
    theme: Theme,
    last_text: String,
    laid_out: bool,
    focused: bool,
    pointer_down: bool,
    /// Set to `true` whenever a same-frame click+edit split or minimized-close drain leaves the
    /// main UI widget's private caret out of sync with this shadow editor. While `true` and this
    /// field stays focused, this shadow editor is the sole authority for subsequent edits.
    authoritative: bool,
    /// Sub-key epoch bumped on Pass 2 to reset CPUI's private `ctx.carets[id]` to a known byte
    /// offset so the visible caret bar and `FrameOutput::ime_area` stay 100% aligned.
    caret_epoch: u64,
    /// When `Some(byte_offset)`, the next clean pass bumps `caret_epoch`, renders `&draft[..pos]`
    /// to initialize `Cursor::at(pos)`, and requests focus so Pass 3 renders the full `draft` with
    /// exact visible caret and IME coordinates in the same `Context::draw` call.
    pending_caret_sync: Option<usize>,
    /// Set on Pass 2 of caret resync so Pass 3 aligns this shadow's `Context` to the exact same
    /// `(Cursor::at(pos), scroll)` state as the main UI and clears `authoritative`.
    pending_post_sync_align: Option<usize>,
}

impl ShadowField {
    fn new(spec: TextFieldSpec, theme: Theme) -> Self {
        let shadow_theme = shadow_theme_of(theme);
        Self {
            ctx: Context::new(shadow_theme),
            spec,
            shadow_width: 0.0,
            shadow_height: 0.0,
            theme: shadow_theme,
            last_text: String::new(),
            laid_out: false,
            focused: false,
            pointer_down: false,
            authoritative: false,
            caret_epoch: 0,
            pending_caret_sync: None,
            pending_post_sync_align: None,
        }
    }

    fn desired_dimensions(&self, rect: Rect, theme: &Theme) -> (f32, f32) {
        let pad_x = if self.spec.grouped {
            control_pad_x(theme, self.spec.small)
        } else {
            0.0
        };
        let fallback_w = if self.shadow_width > 0.5 {
            self.shadow_width
        } else {
            240.0 + 2.0 * pad_x
        };
        let fallback_h = if self.shadow_height > 0.5 {
            self.shadow_height
        } else if let Some(rows) = self.spec.multiline_rows {
            (rows as f32) * 24.0 + 12.0
        } else {
            32.0
        };
        let w = if rect.w > 0.5 {
            rect.w + 2.0 * pad_x
        } else {
            fallback_w
        };
        let h = if rect.h > 0.5 { rect.h } else { fallback_h };
        (w, h)
    }

    fn needs_layout_sync(&self, rect: Rect, theme: &Theme) -> bool {
        if !self.laid_out {
            return true;
        }
        let (w, h) = self.desired_dimensions(rect, theme);
        (self.shadow_width - w).abs() > 0.25
            || (self.shadow_height - h).abs() > 0.25
            || self.theme != shadow_theme_of(*theme)
    }

    fn translate_pointer(&self, rect: Rect, theme: &Theme, ptr: (f32, f32)) -> (f32, f32) {
        let pad_x = if self.spec.grouped {
            control_pad_x(theme, self.spec.small)
        } else {
            0.0
        };
        (ptr.0 - rect.x + pad_x, ptr.1 - rect.y)
    }

    fn sync_layout_and_text(
        &mut self,
        target: &mut Offscreen,
        text: &str,
        rect: Rect,
        theme: Theme,
        now: Instant,
    ) {
        let shadow_theme = shadow_theme_of(theme);
        let (w, h) = self.desired_dimensions(rect, &theme);
        let size_changed = !self.laid_out
            || (self.shadow_width - w).abs() > 0.25
            || (self.shadow_height - h).abs() > 0.25;
        let needs_sync = size_changed || self.theme != shadow_theme || self.last_text != text;
        if !needs_sync {
            return;
        }
        if self.theme != shadow_theme {
            self.ctx.set_theme(shadow_theme);
            self.theme = shadow_theme;
        }
        self.shadow_width = w;
        self.shadow_height = h;
        self.ctx.input.pointer = None;
        self.ctx.input.pressed = false;
        self.ctx.input.released = false;
        self.ctx.input.down = self.pointer_down;
        self.ctx.input.shift = false;
        self.ctx.input.keys.clear();
        self.ctx.input.text.clear();
        self.ctx.input.time = Some(now);
        let mut app = ShadowApp {
            spec: self.spec,
            width: self.shadow_width,
            text: text.to_string(),
            request_focus: false,
            changed: false,
            submitted: false,
            focused: self.focused,
        };
        let _ = self.ctx.frame(target, &mut app);
        // Whenever the input's width or height changes (e.g. a clearable `×` button appearing in
        // Search or QuickCapture, or first layout from 0×0), CPUI's `TextInput::show` computes
        // `scroll_to` and multiline wrapping from `response.last_rect` (the *previous* frame's
        // width). Run a second layout-settle frame so `scroll` and wrap lines immediately match
        // the new viewport dimensions.
        if size_changed {
            self.ctx.input.pointer = None;
            self.ctx.input.pressed = false;
            self.ctx.input.released = false;
            self.ctx.input.down = self.pointer_down;
            self.ctx.input.shift = false;
            self.ctx.input.keys.clear();
            self.ctx.input.text.clear();
            self.ctx.input.time = Some(now);
            let _ = self.ctx.frame(target, &mut app);
        }
        self.laid_out = true;
        self.focused = app.focused;
        self.last_text = app.text;
    }

    fn ensure_focused(&mut self, target: &mut Offscreen, draft: &mut String, now: Instant) {
        if self.focused {
            return;
        }
        self.ctx.input.pointer = None;
        self.ctx.input.pressed = false;
        self.ctx.input.released = false;
        self.ctx.input.down = false;
        self.ctx.input.shift = false;
        self.ctx.input.keys.clear();
        self.ctx.input.text.clear();
        self.ctx.input.time = Some(now);
        let mut app = ShadowApp {
            spec: self.spec,
            width: self.shadow_width.max(1.0),
            text: std::mem::take(draft),
            request_focus: true,
            changed: false,
            submitted: false,
            focused: false,
        };
        let _ = self.ctx.frame(target, &mut app);
        *draft = app.text;
        self.laid_out = true;
        self.focused = app.focused;
        self.last_text = draft.clone();
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_pointer(
        &mut self,
        target: &mut Offscreen,
        draft: &mut String,
        rect: Rect,
        theme: Theme,
        now: Instant,
        pointer: Option<(f32, f32)>,
        pressed: bool,
        released: bool,
        down: bool,
        shift: bool,
    ) {
        self.sync_layout_and_text(target, draft, rect, theme, now);
        self.ctx.input.pointer = pointer.map(|p| self.translate_pointer(rect, &theme, p));
        self.ctx.input.pressed = pressed;
        self.ctx.input.released = released;
        self.ctx.input.down = down;
        self.ctx.input.shift = shift;
        self.ctx.input.keys.clear();
        self.ctx.input.text.clear();
        self.ctx.input.time = Some(now);
        let mut app = ShadowApp {
            spec: self.spec,
            width: self.shadow_width.max(1.0),
            text: std::mem::take(draft),
            request_focus: false,
            changed: false,
            submitted: false,
            focused: self.focused,
        };
        let _ = self.ctx.frame(target, &mut app);
        *draft = app.text;
        self.pointer_down = down;
        self.focused = app.focused;
        self.last_text = draft.clone();
    }

    fn apply_events(
        &mut self,
        target: &mut Offscreen,
        draft: &mut String,
        now: Instant,
        events: &[TextEditEvent],
        ensure_focused: bool,
    ) -> ShadowStepOutcome {
        let mut outcome = ShadowStepOutcome::default();
        if events.is_empty() {
            return outcome;
        }
        if ensure_focused {
            self.ensure_focused(target, draft, now);
        }

        let mut batch_text = String::new();
        let mut batch_keys: Vec<Key> = Vec::new();
        let mut batch_shift = false;

        let flush_batch = |shadow: &mut ShadowField,
                           target: &mut Offscreen,
                           draft: &mut String,
                           text: &mut String,
                           keys: &mut Vec<Key>,
                           shift: bool,
                           outcome: &mut ShadowStepOutcome| {
            if text.is_empty() && keys.is_empty() {
                return;
            }
            shadow.ctx.input.pointer = None;
            shadow.ctx.input.pressed = false;
            shadow.ctx.input.released = false;
            shadow.ctx.input.down = shadow.pointer_down;
            shadow.ctx.input.shift = shift;
            shadow.ctx.input.text.clear();
            shadow.ctx.input.text.push_str(text);
            shadow.ctx.input.keys.clear();
            shadow.ctx.input.keys.extend(keys.iter().copied());
            shadow.ctx.input.time = Some(now);
            let mut app = ShadowApp {
                spec: shadow.spec,
                width: shadow.shadow_width.max(1.0),
                text: std::mem::take(draft),
                request_focus: false,
                changed: false,
                submitted: false,
                focused: shadow.focused,
            };
            let frame_out = shadow.ctx.frame(target, &mut app);
            *draft = app.text;
            shadow.focused = app.focused;
            shadow.last_text = draft.clone();
            outcome.changed |= app.changed;
            outcome.submitted |= app.submitted;
            if let Some(clip) = frame_out.clipboard {
                outcome.clipboard = Some(clip);
            }
            text.clear();
            keys.clear();
        };

        for event in events {
            match event {
                TextEditEvent::Text(s) => {
                    if s.is_empty() {
                        continue;
                    }
                    // In CPUI's `Editor::keys`, `input.text` runs before `input.keys`, so any
                    // text arriving *after* queued keys must execute in the next batch.
                    if !batch_keys.is_empty() {
                        flush_batch(
                            self,
                            target,
                            draft,
                            &mut batch_text,
                            &mut batch_keys,
                            batch_shift,
                            &mut outcome,
                        );
                    }
                    batch_text.push_str(s);
                }
                TextEditEvent::Key { key, shift } => {
                    if *key == Key::Tab || *key == Key::Space {
                        continue;
                    }
                    if !is_text_edit_key(*key) && *key != Key::Escape {
                        continue;
                    }
                    if !batch_keys.is_empty() && batch_shift != *shift {
                        flush_batch(
                            self,
                            target,
                            draft,
                            &mut batch_text,
                            &mut batch_keys,
                            batch_shift,
                            &mut outcome,
                        );
                    }
                    batch_shift = *shift;
                    batch_keys.push(*key);
                }
            }
        }
        flush_batch(
            self,
            target,
            draft,
            &mut batch_text,
            &mut batch_keys,
            batch_shift,
            &mut outcome,
        );

        outcome
    }

    /// Probes the current collapsed caret byte offset in `draft` using CPUI's own editor without
    /// permanently altering `self.ctx`. Returns `None` if an active selection exists (so the
    /// caller preserves `authoritative = true` and never destroys the selection).
    fn probe_collapsed_caret(
        &mut self,
        target: &mut Offscreen,
        draft: &str,
        now: Instant,
    ) -> Option<usize> {
        let mut probe = draft.to_string();
        self.ensure_focused(target, &mut probe, now);

        // 1. Non-destructive selection check via `Key::Copy`.
        let copy_out = self.apply_events(
            target,
            &mut probe,
            now,
            &[TextEditEvent::Key {
                key: Key::Copy,
                shift: false,
            }],
            false,
        );
        if copy_out.clipboard.is_some() {
            return None;
        }

        // 2. Pick a Private Use Area sentinel absent from `draft` (Grapheme_Cluster_Break = Other,
        //    so it never merges with surrounding characters).
        let sentinel = (0xE000u32..=0xE0FF)
            .filter_map(char::from_u32)
            .find(|&ch| !draft.contains(ch))?;
        let mut sentinel_buf = [0u8; 4];
        let sentinel_str = sentinel.encode_utf8(&mut sentinel_buf);

        let _ = self.apply_events(
            target,
            &mut probe,
            now,
            &[TextEditEvent::Text(sentinel_str.to_string())],
            false,
        );
        let caret_byte = probe.find(sentinel)?;
        let expected_len = draft.len() + sentinel_str.len();
        let valid = probe.len() == expected_len
            && draft.is_char_boundary(caret_byte)
            && probe[..caret_byte] == draft[..caret_byte]
            && probe[caret_byte + sentinel_str.len()..] == draft[caret_byte..];

        // 3. Immediately Backspace the sentinel to restore exact text and caret position.
        let _ = self.apply_events(
            target,
            &mut probe,
            now,
            &[TextEditEvent::Key {
                key: Key::Backspace,
                shift: false,
            }],
            false,
        );
        if valid && probe == draft {
            Some(caret_byte)
        } else {
            None
        }
    }

    /// Rebuilds this shadow's private [`Context`] through the exact same two-pass prefix -> full
    /// sequence used to resync the main UI widget's caret, leaving both editors with identical
    /// `(Cursor::at(caret_byte), scroll)` state.
    fn reset_to_collapsed_caret(
        &mut self,
        target: &mut Offscreen,
        draft: &str,
        caret_byte: usize,
        rect: Rect,
        theme: Theme,
        now: Instant,
    ) {
        if caret_byte > draft.len() || !draft.is_char_boundary(caret_byte) {
            return;
        }
        let shadow_theme = shadow_theme_of(theme);
        let (w, h) = self.desired_dimensions(rect, &theme);
        self.ctx = Context::new(shadow_theme);
        self.theme = shadow_theme;
        self.shadow_width = w;
        self.shadow_height = h;
        self.pointer_down = false;

        // Pass A: fresh `Context` + prefix sets `Cursor::at(caret_byte)` and lays out `(w, h)`.
        self.ctx.input.time = Some(now);
        let mut prefix_app = ShadowApp {
            spec: self.spec,
            width: self.shadow_width.max(1.0),
            text: draft[..caret_byte].to_string(),
            request_focus: true,
            changed: false,
            submitted: false,
            focused: false,
        };
        let _ = self.ctx.frame(target, &mut prefix_app);

        // Pass B: full `draft` with `last_rect = (w, h)` keeps `Cursor::at(caret_byte)` and runs
        // `scroll_to` identically to the main UI's Pass 3.
        self.ctx.input.time = Some(now);
        let mut full_app = ShadowApp {
            spec: self.spec,
            width: self.shadow_width.max(1.0),
            text: draft.to_string(),
            request_focus: false,
            changed: false,
            submitted: false,
            focused: true,
        };
        let _ = self.ctx.frame(target, &mut full_app);

        self.laid_out = true;
        self.focused = full_app.focused;
        self.last_text = full_app.text;
        self.authoritative = false;
    }
}

fn shadow_theme_of(mut theme: Theme) -> Theme {
    theme.motion = 0.0;
    theme
}

fn control_pad_x(theme: &Theme, small: bool) -> f32 {
    let control_padding = if small {
        theme.spacing * 1.25
    } else {
        theme.spacing * 1.75
    };
    control_padding * 10.0 / 14.0
}

#[derive(Debug, Clone, Default)]
enum FramePlan {
    #[default]
    Normal,
    Split {
        pre_click: Vec<TextEditEvent>,
        post_click: Vec<TextEditEvent>,
    },
    /// Suppresses CPUI's raw `Input` edits and applies `events` (possibly empty) through the
    /// focused field's `ShadowField` instead. Covers both Pass-2 `hold_later()` suppression and
    /// post-minimize-restore deduplication when a lock-rejected minimized close already consumed a
    /// buffered prefix.
    OverrideEdits { events: Vec<TextEditEvent> },
}

/// Tracks text/keys/clicks already applied during a minimized `close_requested` drain that failed
/// to close (e.g. SQLite write lock). When the window later restores and CPUI runs its first
/// `App::ui` pass with that still-buffered `view.ctx.input` prefix, we strip the already-applied
/// prefix once so characters are never double-written.
#[derive(Debug, Default)]
struct PredrainedCloseBuffer {
    text: String,
    keys: Vec<Key>,
    clicks: usize,
}

impl PredrainedCloseBuffer {
    fn is_empty(&self) -> bool {
        self.text.is_empty() && self.keys.is_empty() && self.clicks == 0
    }

    fn clear(&mut self) {
        self.text.clear();
        self.keys.clear();
        self.clicks = 0;
    }

    fn record_cpui_items(&mut self, items: &[(CloseInputItem, bool)]) {
        for (item, delivered_to_cpui) in items {
            if !*delivered_to_cpui {
                continue;
            }
            match item {
                CloseInputItem::Edit(TextEditEvent::Text(s)) => self.text.push_str(s),
                CloseInputItem::Edit(TextEditEvent::Key { key, .. }) if is_text_edit_key(*key) => {
                    self.keys.push(*key);
                }
                CloseInputItem::Edit(TextEditEvent::Key { .. }) => {}
                CloseInputItem::LeftClick { .. } => {
                    self.clicks += 1;
                }
            }
        }
    }

    /// Strips any matching already-applied prefix from `input`.
    /// Returns `Some((remaining_events, consumed_click))` if at least one text char, edit key, or
    /// click was deduplicated; otherwise clears the buffer and returns `None`.
    fn strip_from_input(
        &mut self,
        input: &Input,
        ignore_stale_press: bool,
        allow_stale_partial_text: bool,
    ) -> Option<(Vec<TextEditEvent>, bool)> {
        if self.is_empty() {
            return None;
        }
        let input_keys: Vec<Key> = input
            .keys
            .iter()
            .copied()
            .filter(|&k| is_text_edit_key(k))
            .collect();
        let effective_pressed = input.pressed && !ignore_stale_press;
        if input.text.is_empty() && input_keys.is_empty() && !effective_pressed {
            // The restore frame carried no new input or new click (any `input.pressed` was
            // purely stale pre-minimize/minimized CPUI state). Disarm cleanly.
            self.clear();
            return None;
        }
        if self.clicks > 0 && !input.pressed {
            // If CPUI had buffered this pre-close batch (which included a click), `input.pressed`
            // would still be set on the first restored frame. Its absence means CPUI carries only
            // brand-new restore-frame input that must never be stripped.
            self.clear();
            return None;
        }

        // CPUI's `Input::hold_later()` can split buffered text across Pass 1 and Pass 2 of a
        // single `Context::draw` call ONLY when a non-Space key precedes trailing text. Never
        // match a proper prefix of `self.text` otherwise unless the native Win32 hook confirms
        // zero new keyboard/IME input arrived since minimized close (`allow_stale_partial_text`,
        // covering winit dropping an orphaned `WM_CHAR` from a stale pre-close burst).
        let split_by_hold_later =
            !input_keys.is_empty() && !self.keys.is_empty() && self.keys.starts_with(&input_keys);

        let (rem_text, consumed_text) = if input.text.starts_with(&self.text) {
            (&input.text[self.text.len()..], self.text.len())
        } else if (split_by_hold_later || allow_stale_partial_text)
            && self.text.starts_with(&input.text)
        {
            ("", input.text.len())
        } else {
            self.clear();
            return None;
        };

        let (rem_keys, consumed_keys) = if input_keys.starts_with(&self.keys) {
            (&input_keys[self.keys.len()..], self.keys.len())
        } else if split_by_hold_later
            || (allow_stale_partial_text && self.keys.starts_with(&input_keys))
        {
            (&[][..], input_keys.len())
        } else {
            self.clear();
            return None;
        };

        let consumed_click = input.pressed && self.clicks > 0;
        if consumed_text == 0 && consumed_keys == 0 && !consumed_click {
            self.clear();
            return None;
        }

        self.text.drain(..consumed_text);
        self.keys.drain(..consumed_keys);
        if consumed_click {
            self.clicks -= 1;
        }

        let mut remaining = Vec::new();
        if !rem_text.is_empty() {
            remaining.push(TextEditEvent::Text(rem_text.to_string()));
        }
        for &key in rem_keys {
            remaining.push(TextEditEvent::Key {
                key,
                shift: input.shift,
            });
        }
        Some((remaining, consumed_click))
    }
}

/// Tracks text/keys already applied from Win32/test segments on Pass 1 of a split frame that
/// CPUI's `Input::hold_later()` will release on Pass 2 of the same `Context::draw` call.
#[derive(Debug, Default)]
struct PendingHeldSuppression {
    remaining_text: String,
    remaining_keys: Vec<Key>,
}

impl PendingHeldSuppression {
    fn is_empty(&self) -> bool {
        self.remaining_text.is_empty() && self.remaining_keys.is_empty()
    }

    fn clear(&mut self) {
        self.remaining_text.clear();
        self.remaining_keys.clear();
    }

    fn record_excess(&mut self, applied: &[&[TextEditEvent]], pass1_input: &Input) {
        self.clear();
        let mut total_text = String::new();
        let mut total_keys = Vec::new();
        for slice in applied {
            for ev in *slice {
                match ev {
                    TextEditEvent::Text(s) => total_text.push_str(s),
                    TextEditEvent::Key { key, .. } if is_text_edit_key(*key) => {
                        total_keys.push(*key);
                    }
                    TextEditEvent::Key { .. } => {}
                }
            }
        }
        if let Some(rest) = total_text.strip_prefix(&pass1_input.text) {
            self.remaining_text = rest.to_string();
        }
        let pass1_edit_keys: Vec<Key> = pass1_input
            .keys
            .iter()
            .copied()
            .filter(|&k| is_text_edit_key(k))
            .collect();
        if total_keys.starts_with(&pass1_edit_keys) {
            self.remaining_keys = total_keys[pass1_edit_keys.len()..].to_vec();
        }
    }

    fn strip_from_input(&mut self, input: &Input) -> Option<Vec<TextEditEvent>> {
        if self.is_empty() {
            return None;
        }
        let input_keys: Vec<Key> = input
            .keys
            .iter()
            .copied()
            .filter(|&k| is_text_edit_key(k))
            .collect();
        if self.remaining_text.starts_with(&input.text)
            && self.remaining_keys.starts_with(&input_keys)
        {
            self.remaining_text.drain(..input.text.len());
            self.remaining_keys.drain(..input_keys.len());
            return Some(Vec::new());
        }
        if input.text.starts_with(&self.remaining_text)
            && input_keys.starts_with(&self.remaining_keys)
        {
            let rem_text = &input.text[self.remaining_text.len()..];
            let rem_keys = &input_keys[self.remaining_keys.len()..];
            self.clear();
            let mut remaining = Vec::new();
            if !rem_text.is_empty() {
                remaining.push(TextEditEvent::Text(rem_text.to_string()));
            }
            for &key in rem_keys {
                remaining.push(TextEditEvent::Key {
                    key,
                    shift: input.shift,
                });
            }
            return Some(remaining);
        }
        self.clear();
        None
    }
}

#[cfg(test)]
enum TestFrameOverride {
    Order(FramePressInputOrder),
    Segments(FrameEditSegments),
}

/// Application-wide focus tracker, native CPUI [`ShadowField`] manager, Win32 pre/post-click
/// event segmenter, and minimized-close unconsumed input drainer across build passes.
pub struct TextEditTracker {
    /// Field that held focus at the end of the previous build pass.
    prev_focused: Option<TextFieldKey>,
    /// Field reporting focus during the current build pass.
    current_focused: Option<TextFieldKey>,
    /// Shared offscreen rendering surface for all [`ShadowField`] instances.
    shadow_target: Option<ShadowTarget>,
    /// Per-field native CPUI shadow editors.
    shadows: HashMap<TextFieldKey, ShadowField>,
    /// Monotonic base instant combined with `Ui::elapsed()` so double/triple clicks in shadow
    /// editors match the main `Context` clock deterministically.
    shadow_epoch: Instant,
    /// Extra time offset bumped by 1s whenever a pointer press lands on a different widget or
    /// button, breaking CPUI's 500ms multi-click window across intervening non-field clicks.
    shadow_click_break: std::time::Duration,
    /// Last text field that received a pointer press (for multi-click run continuity).
    last_pressed_field: Option<TextFieldKey>,
    /// Whether `ui.input().pressed` was true during the current pass.
    pass_had_press: bool,
    /// Which text field (if any) received a pointer press during the current pass.
    pass_pressed_field: Option<TextFieldKey>,
    /// Pointer position observed on the previous completed pass (used to distinguish a stationary
    /// held button on Pass 2 from an actual drag on a later frame).
    last_pass_pointer: Option<(f32, f32)>,
    current_pass_pointer: Option<(f32, f32)>,
    /// Last observed display scale factor (used for minimized-close coordinate conversion and
    /// shadow target creation).
    last_scale: f32,
    /// Last observed UI theme (used if minimized close creates a shadow field).
    last_theme: Theme,
    /// Tracked fields rendered during the current build pass, in render order.
    pass_rendered_fields: Vec<(TextFieldKey, Rect)>,
    /// Tracked fields rendered during the last completed visible UI pass, in render order.
    /// Retained while minimized (when CPUI skips `App::ui`) for hit-testing cross-field clicks
    /// during minimized-close draining.
    last_rendered_fields: Vec<(TextFieldKey, Rect)>,
    /// Tracks how many build passes have run with the same `ui.elapsed()` (i.e. inside one
    /// `Context::draw` call, capped at `MAX_PASSES = 4`).
    last_pass_elapsed: Option<std::time::Duration>,
    same_elapsed_passes: u32,
    /// Current pass coordination plan.
    frame_plan: FramePlan,
    /// Ensures `prev_focused` consumes `pre_click` at most once per pass.
    prev_focused_consumed_edit: bool,
    /// Tracks held-back CPUI input already applied during Pass 1 of a split frame.
    pending_suppress: PendingHeldSuppression,
    /// Tracks inputs already drained during a minimized `close_requested` that was rejected (e.g.
    /// SQLite write lock), so restoring the window does not double-apply CPUI's buffered prefix.
    predrained_close: PredrainedCloseBuffer,
    /// When a lock-rejected minimized `close_requested` replayed inputs (potentially switching
    /// focus to another field or blurring), records the final logical focus target so the first
    /// restored `App::ui` pass aligns CPUI's `ctx.focus` and `FrameOutput::ime_area` with it.
    pending_restore_focus: Option<Option<TextFieldKey>>,
    /// The field that held CPUI's focus prior to a lock-rejected minimized close replay (used to
    /// detach stale CPUI focus on restore when the replay blurred or switched fields).
    restore_blur_field: Option<TextFieldKey>,
    /// Per-pass snapshot of `pending_restore_focus` active during the current `App::ui` pass.
    pass_restore_focus: Option<Option<TextFieldKey>>,
    /// Per-pass snapshot of `restore_blur_field` active during the current `App::ui` pass.
    pass_restore_blur: Option<TextFieldKey>,
    /// `true` on a restore pass whose `ui.input().pressed`/`released`/`down` is stale pre-minimize
    /// CPUI pointer state (zero brand-new clicks since minimized close).
    pass_ignore_stale_press: bool,
    /// Monotonic epoch mixed into all tracked field widget IDs; bumped once on a restore pass that
    /// ignores stale CPUI pointer state so no tracked field sees `hovered() && input.pressed`.
    restore_epoch: u64,
    /// Tracks whether the previous pass carried `Key::Tab` so newly Tab-focused fields select all.
    prev_pass_had_tab: bool,
    current_pass_had_tab: bool,
    /// Test-only one-shot override for simulating Win32 ordering / mixed pre+post segments.
    #[cfg(test)]
    test_frame_override: Option<TestFrameOverride>,
    /// Test-only one-shot unconsumed input stream for simulating minimized `WM_CLOSE` draining,
    /// paired with whether the Win32 queue drained completely.
    #[cfg(test)]
    test_unconsumed_close_items: Option<(Vec<CloseInputItem>, bool)>,
    /// Reference-counted per-thread Win32 `WH_GETMESSAGE` hook guard.
    #[cfg(windows)]
    _win32_hook: Option<win32_hook::HookGuard>,
}

impl Default for TextEditTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl TextEditTracker {
    /// Creates a new tracker and installs the per-thread Win32 `WH_GETMESSAGE` hook on Windows.
    pub fn new() -> Self {
        Self {
            prev_focused: None,
            current_focused: None,
            shadow_target: None,
            shadows: HashMap::new(),
            shadow_epoch: Instant::now(),
            shadow_click_break: std::time::Duration::ZERO,
            last_pressed_field: None,
            pass_had_press: false,
            pass_pressed_field: None,
            last_pass_pointer: None,
            current_pass_pointer: None,
            last_scale: 1.0,
            last_theme: Theme::light(),
            pass_rendered_fields: Vec::new(),
            last_rendered_fields: Vec::new(),
            last_pass_elapsed: None,
            same_elapsed_passes: 0,
            frame_plan: FramePlan::Normal,
            prev_focused_consumed_edit: false,
            pending_suppress: PendingHeldSuppression::default(),
            predrained_close: PredrainedCloseBuffer::default(),
            pending_restore_focus: None,
            restore_blur_field: None,
            pass_restore_focus: None,
            pass_restore_blur: None,
            pass_ignore_stale_press: false,
            restore_epoch: 0,
            prev_pass_had_tab: false,
            current_pass_had_tab: false,
            #[cfg(test)]
            test_frame_override: None,
            #[cfg(test)]
            test_unconsumed_close_items: None,
            #[cfg(windows)]
            _win32_hook: win32_hook::HookGuard::install(),
        }
    }

    /// Returns the field that held focus at the end of the previous completed UI pass.
    pub fn focused_field(&self) -> Option<TextFieldKey> {
        self.prev_focused
    }

    /// Immediately evicts any cached shadow editors associated with a deleted task or project.
    pub fn remove_entity(&mut self, id: Uuid) {
        let matches_entity = |key: TextFieldKey| {
            matches!(
                key,
                TextFieldKey::StageProjectTitle(eid)
                    | TextFieldKey::StageProjectNote(eid)
                    | TextFieldKey::InspectorTaskTitle(eid)
                    | TextFieldKey::InspectorTaskDefer(eid)
                    | TextFieldKey::InspectorTaskDue(eid)
                    | TextFieldKey::InspectorTaskEstimate(eid)
                    | TextFieldKey::InspectorTaskNote(eid)
                    | TextFieldKey::InspectorTaskTagInput(eid)
                    | TextFieldKey::InspectorProjectTitle(eid)
                    | TextFieldKey::InspectorProjectDefer(eid)
                    | TextFieldKey::InspectorProjectDue(eid)
                    | TextFieldKey::InspectorProjectNote(eid)
                    if eid == id
            )
        };
        self.shadows.retain(|&key, _| !matches_entity(key));
        self.last_rendered_fields
            .retain(|&(key, _)| !matches_entity(key));
        if self.prev_focused.is_some_and(matches_entity) {
            self.prev_focused = None;
        }
        if let Some(Some(k)) = self.pending_restore_focus
            && matches_entity(k)
        {
            self.pending_restore_focus = Some(None);
        }
        if self.restore_blur_field.is_some_and(matches_entity) {
            self.restore_blur_field = None;
        }
        if self.shadows.capacity() > 16 && self.shadows.len() * 4 <= self.shadows.capacity() {
            self.shadows.shrink_to_fit();
        }
    }

    /// Number of live [`ShadowField`] instances currently retained in memory (for leak tests).
    #[cfg(test)]
    pub fn shadow_count(&self) -> usize {
        self.shadows.len()
    }

    /// Overrides press-vs-edit ordering for the next frame that carries both `input.pressed` and
    /// text/editing input (used by `cpui::Offscreen` tests).
    #[cfg(test)]
    pub fn set_next_press_order_for_test(&mut self, order: FramePressInputOrder) {
        self.test_frame_override = Some(TestFrameOverride::Order(order));
    }

    /// Overrides the exact pre-click and post-click event segments for the next frame carrying
    /// `input.pressed` (used by `cpui::Offscreen` tests).
    #[cfg(test)]
    pub fn set_next_frame_segments_for_test(
        &mut self,
        pre_click: Vec<TextEditEvent>,
        post_click: Vec<TextEditEvent>,
    ) {
        self.test_frame_override = Some(TestFrameOverride::Segments(FrameEditSegments {
            pre_click,
            saw_click: true,
            post_click,
        }));
    }

    /// Injects unconsumed edit events that arrived before a minimized `WM_CLOSE` (used by
    /// `cpui::Offscreen` tests without a native Win32 message queue).
    #[cfg(test)]
    pub fn set_unconsumed_close_events_for_test(&mut self, events: Vec<TextEditEvent>) {
        self.test_unconsumed_close_items =
            Some((events.into_iter().map(CloseInputItem::Edit).collect(), true));
    }

    /// Injects a full ordered stream of unconsumed edit and left-click items that arrived before a
    /// minimized `WM_CLOSE` (used by `cpui::Offscreen` tests).
    #[cfg(test)]
    pub fn set_unconsumed_close_items_for_test(&mut self, items: Vec<CloseInputItem>) {
        self.test_unconsumed_close_items = Some((items, true));
    }

    /// Injects a truncated minimized-close batch (`drained_completely = false`) to verify that
    /// `close_requested` flushes the drained prefix yet refuses to exit while queued input remains.
    #[cfg(test)]
    pub fn set_incomplete_unconsumed_close_items_for_test(&mut self, items: Vec<CloseInputItem>) {
        self.test_unconsumed_close_items = Some((items, false));
    }

    /// Drains the full ordered stream of unconsumed edit and click events captured since the last
    /// rendered UI pass (for use when the window is minimized and CPUI skips `App::ui` before
    /// `close_requested`), returning `(items_with_cpui_flags, drained_completely)`.
    pub fn take_unconsumed_items_for_close(&mut self) -> (Vec<(CloseInputItem, bool)>, bool) {
        #[cfg(test)]
        if let Some((items, drained)) = self.test_unconsumed_close_items.take() {
            return (
                items.into_iter().map(|item| (item, true)).collect(),
                drained,
            );
        }
        #[cfg(windows)]
        {
            let drained_completely = win32_hook::drain_pending_main_window_input_messages();
            (
                win32_hook::take_close_timeline_with_cpui_flags(),
                drained_completely,
            )
        }
        #[cfg(not(windows))]
        {
            (Vec::new(), true)
        }
    }

    /// Records the items drained during a minimized `close_requested` so that if closing is
    /// rejected (e.g. by a SQLite write lock) and the window later restores, CPUI's buffered
    /// `view.ctx.input` prefix (for items actually delivered to winit/CPUI) is stripped once
    /// instead of being applied a second time, and CPUI's main-window focus & IME area are synced
    /// to `final_focused`.
    pub fn record_predrained_close_items(
        &mut self,
        items: &[(CloseInputItem, bool)],
        final_focused: Option<TextFieldKey>,
    ) {
        if items.is_empty() {
            return;
        }
        if self.restore_blur_field.is_none() {
            self.restore_blur_field = self.prev_focused;
        }
        self.predrained_close.record_cpui_items(items);
        self.prev_focused = final_focused;
        self.pending_restore_focus = Some(final_focused);
        for (&key, shadow) in &mut self.shadows {
            if Some(key) != final_focused {
                shadow.pointer_down = false;
                shadow.authoritative = false;
                shadow.pending_caret_sync = None;
                shadow.pending_post_sync_align = None;
            }
        }
    }

    /// Clears any armed post-minimize-restore deduplication, focus-sync, and preserved Win32
    /// close-drain state (called once a minimized close succeeds).
    pub fn clear_predrained_close(&mut self) {
        self.predrained_close.clear();
        self.pending_restore_focus = None;
        self.restore_blur_field = None;
        self.pass_restore_focus = None;
        self.pass_restore_blur = None;
        #[cfg(windows)]
        {
            win32_hook::clear_preserved_close_messages();
            win32_hook::clear_absorbed_external_close_text();
        }
    }

    /// Re-posts any non-input main-window Win32 messages (e.g. `WM_SYSCOMMAND(SC_RESTORE)` or
    /// `WM_TIMER`) that had to be temporarily moved aside while draining queued input ahead of a
    /// rejected minimized `close_requested`.
    pub fn restore_preserved_close_messages(&mut self) {
        #[cfg(windows)]
        win32_hook::restore_preserved_close_messages();
    }

    fn last_rendered_rect(&self, key: TextFieldKey) -> Option<Rect> {
        self.last_rendered_fields
            .iter()
            .rev()
            .find_map(|&(k, r)| (k == key && r.w > 0.0 && r.h > 0.0).then_some(r))
    }

    /// Hit-tests client coordinates from a minimized-close `WM_LBUTTONDOWN` against the text
    /// inputs rendered on the last visible UI pass. Returns the matched [`TextFieldKey`] and the
    /// converted logical `(x, y)` coordinates.
    pub fn hit_test_rendered_field(
        &self,
        x: f32,
        y: f32,
        is_logical: bool,
    ) -> Option<(TextFieldKey, (f32, f32))> {
        let scale = if !is_logical && self.last_scale.is_finite() && self.last_scale > 0.0 {
            self.last_scale
        } else {
            1.0
        };
        let lx = x / scale;
        let ly = y / scale;
        let contains = |r: Rect| {
            r.w > 0.0 && r.h > 0.0 && lx >= r.x && lx <= r.x + r.w && ly >= r.y && ly <= r.y + r.h
        };
        if let Some((key, _)) = self
            .last_rendered_fields
            .iter()
            .rev()
            .find(|&&(_, r)| contains(r))
        {
            return Some((*key, (lx, ly)));
        }
        // Secondary pass for grouped inputs (`Search`, `QuickCapture`) whose outer frame includes
        // horizontal padding and a leading icon to the left of the inner text leaf.
        let theme = &self.last_theme;
        for &(key, r) in self.last_rendered_fields.iter().rev() {
            let spec = key.spec();
            if !spec.grouped || r.w <= 0.0 || r.h <= 0.0 {
                continue;
            }
            let pad_x = control_pad_x(theme, spec.small);
            let font_size = if spec.small {
                theme.font_size_sm
            } else {
                theme.font_size
            };
            let icon_extra = font_size + 2.0 + theme.spacing * 0.75;
            let outer = Rect::new(
                r.x - pad_x - icon_extra,
                r.y,
                r.w + 2.0 * pad_x + icon_extra,
                r.h,
            );
            if contains(outer) {
                return Some((key, (lx, ly)));
            }
        }
        None
    }

    /// Applies an unconsumed left click directly to `key`'s [`ShadowField`] at `logical_pt`
    /// without requiring a live [`Ui`] pass (used by minimized `WM_CLOSE`).
    pub fn apply_unconsumed_click_to_field(
        &mut self,
        key: TextFieldKey,
        draft: &mut String,
        logical_pt: (f32, f32),
        shift: bool,
    ) {
        let spec = key.spec();
        let theme = self.last_theme;
        let scale = self.last_scale;
        let rect = self
            .last_rendered_rect(key)
            .unwrap_or_else(|| Rect::new(0.0, 0.0, 0.0, 0.0));
        let now = Instant::now() + self.shadow_click_break;
        let shadow = self
            .shadows
            .entry(key)
            .or_insert_with(|| ShadowField::new(spec, theme));
        let (w, h) = shadow.desired_dimensions(rect, &theme);
        let Some(target) = ShadowTarget::ensure(&mut self.shadow_target, w, h, scale) else {
            return;
        };
        shadow.apply_pointer(
            target,
            draft,
            rect,
            theme,
            now,
            Some(logical_pt),
            true,
            true,
            false,
            shift,
        );
        shadow.authoritative = true;
    }

    /// Applies unconsumed edit events directly to `key`'s [`ShadowField`] and writes the resulting
    /// text back to `draft` without requiring a live [`Ui`] pass (used by minimized `WM_CLOSE`).
    pub fn apply_unconsumed_events_to_field(
        &mut self,
        key: TextFieldKey,
        draft: &mut String,
        events: &[TextEditEvent],
    ) -> bool {
        if events.is_empty() {
            return false;
        }
        let spec = key.spec();
        let theme = self.last_theme;
        let scale = self.last_scale;
        let rect = self
            .last_rendered_rect(key)
            .unwrap_or_else(|| Rect::new(0.0, 0.0, 0.0, 0.0));
        let now = Instant::now() + self.shadow_click_break;
        let shadow = self
            .shadows
            .entry(key)
            .or_insert_with(|| ShadowField::new(spec, theme));
        let (w, h) = shadow.desired_dimensions(rect, &theme);
        let Some(target) = ShadowTarget::ensure(&mut self.shadow_target, w, h, scale) else {
            return false;
        };
        let before = draft.clone();
        shadow.sync_layout_and_text(target, draft, rect, theme, now);
        let outcome = shadow.apply_events(target, draft, now, events, true);
        shadow.authoritative = true;
        *draft != before || outcome.changed
    }

    /// Must be called once at the start of every [`cpui::App::ui`] build pass.
    pub fn begin_pass(&mut self, ui: &Ui<'_>) {
        self.last_scale = ui.scale_factor();
        self.last_theme = ui.theme();
        let elapsed = ui.elapsed();
        if self.last_pass_elapsed == Some(elapsed) {
            self.same_elapsed_passes = self.same_elapsed_passes.saturating_add(1);
        } else {
            self.last_pass_elapsed = Some(elapsed);
            self.same_elapsed_passes = 1;
        }
        let input = ui.input();
        let has_edit = has_text_edit_input(input);
        let is_new_frame = self.same_elapsed_passes == 1;

        // Always record Fovea's main Win32 HWND on rendered passes and drain the Win32 hook
        // snapshot on every pass so messages already delivered to CPUI can never leak into a later
        // frame or a subsequent minimized `WM_CLOSE`. Unconfirmed `WM_KEYDOWN` entries whose
        // delayed `WM_CHAR` has not arrived yet are carried over in-place across intervening paint
        // frames (preserving their original pre-click slot) unless they precede a click executed on
        // this pass.
        #[cfg(windows)]
        let native_hook_active = win32_hook::observe_main_window();
        #[cfg(not(windows))]
        let native_hook_active = false;
        #[cfg(windows)]
        let (native_segments, newly_detached_fallbacks) =
            win32_hook::take_frame_segments_with_fallbacks(
                input.pressed,
                is_new_frame,
                input.pressed || has_edit,
            );
        #[cfg(windows)]
        let absorbed_external_close_text = win32_hook::take_absorbed_external_close_text();
        #[cfg(not(windows))]
        let native_segments = FrameEditSegments::default();

        #[cfg(windows)]
        if !absorbed_external_close_text.is_empty()
            && (!self.predrained_close.is_empty() || self.pending_restore_focus.is_some())
        {
            self.predrained_close
                .text
                .push_str(&absorbed_external_close_text);
        }

        self.prev_pass_had_tab = self.current_pass_had_tab;
        self.current_pass_had_tab = input.keys.contains(&Key::Tab);
        self.prev_focused_consumed_edit = false;
        self.current_focused = None;
        self.pass_had_press = input.pressed;
        self.pass_pressed_field = None;
        self.current_pass_pointer = input.pointer;
        self.pass_rendered_fields.clear();
        self.pass_restore_focus = None;
        self.pass_restore_blur = None;
        self.pass_ignore_stale_press = false;

        // Detect stale CPUI pointer state (`input.pressed`/`released`/`down`) left behind from
        // before or during a minimized close when zero brand-new clicks arrived since the close
        // drain. Ignoring this stale pointer state prevents it from canceling `pending_restore_focus`
        // or resetting the restored field's caret to index 0.
        let restoring_from_minimized_close =
            self.pending_restore_focus.is_some() || !self.predrained_close.is_empty();
        let native_has_click = native_segments.saw_click;
        let native_has_edits =
            !native_segments.pre_click.is_empty() || !native_segments.post_click.is_empty();
        let no_new_restore_click = if native_hook_active {
            !native_has_click
        } else {
            self.predrained_close.clicks > 0
        };
        let stale_restore_press =
            restoring_from_minimized_close && input.pressed && no_new_restore_click;
        let ignore_stale_restore_pointer = restoring_from_minimized_close
            && (input.pressed || input.released || input.down)
            && no_new_restore_click;
        let effective_pressed = input.pressed && !stale_restore_press;
        let allow_stale_partial_text = native_hook_active && !native_has_edits;

        // If a prior minimized `close_requested` already drained buffered input into drafts and
        // stayed open (e.g. due to a SQLite write lock), strip that already-applied prefix once
        // when the window restores so CPUI's buffered `view.ctx.input` never double-writes it,
        // and realign main-window CPUI focus & IME to the post-replay active field.
        if !self.predrained_close.is_empty()
            && let Some((remaining_events, consumed_click)) = self
                .predrained_close
                .strip_from_input(input, stale_restore_press, allow_stale_partial_text)
        {
            if effective_pressed && (!consumed_click || native_has_click) {
                // A brand-new click arrived on the restore frame alongside the stale prefix:
                // keep CPUI's polluted `input` away from drafts via `Split` and let the new click
                // determine focus.
                self.pending_restore_focus = None;
                self.restore_blur_field = None;
                self.frame_plan = FramePlan::Split {
                    pre_click: remaining_events,
                    post_click: Vec::new(),
                };
            } else {
                self.pass_restore_focus = self.pending_restore_focus;
                self.pass_restore_blur = self.restore_blur_field;
                if ignore_stale_restore_pointer {
                    self.pass_ignore_stale_press = true;
                    self.pass_had_press = false;
                    self.restore_epoch = self.restore_epoch.wrapping_add(1);
                }
                self.frame_plan = FramePlan::OverrideEdits {
                    events: remaining_events,
                };
            }
            return;
        }

        if let Some(target_focus) = self.pending_restore_focus {
            if effective_pressed {
                // A brand-new pointer press arrived on the restore frame without any stale
                // buffered prefix: let normal/split click handling decide the new focus.
                self.pending_restore_focus = None;
                self.restore_blur_field = None;
            } else {
                // No stale buffered prefix (e.g. Win32 `PeekMessageW(PM_REMOVE)` already dequeued
                // the pre-minimize messages before winit saw them), or stale CPUI pointer state
                // without any new click, or new typing arrived on the restore frame before CPUI
                // synced `ctx.focus` to `target_focus`. Route through `OverrideEdits` so the old
                // pre-minimize field never steals focus or absorbs the new characters, and
                // `target_focus` explicitly claims CPUI focus & IME.
                self.pass_restore_focus = Some(target_focus);
                self.pass_restore_blur = self.restore_blur_field;
                if ignore_stale_restore_pointer {
                    self.pass_ignore_stale_press = true;
                    self.pass_had_press = false;
                    self.restore_epoch = self.restore_epoch.wrapping_add(1);
                }
                let events = if native_hook_active && ignore_stale_restore_pointer {
                    // When CPUI still carries stale pre-close pointer state and `strip_from_input`
                    // disarmed (e.g. winit dropped an orphaned `WM_CHAR` leaving a partial text
                    // buffer), trust only brand-new edits observed by the native Win32 hook since
                    // the minimized close.
                    #[cfg(windows)]
                    if !native_segments.pre_click.is_empty() {
                        win32_hook::commit_detached_fallbacks(newly_detached_fallbacks);
                    }
                    native_segments.pre_click
                } else if has_edit {
                    events_from_cpui_input(input)
                } else {
                    Vec::new()
                };
                self.frame_plan = FramePlan::OverrideEdits { events };
                return;
            }
        }

        // If Pass 1 of a split frame already applied events that CPUI's `hold_later()` (or a
        // delayed `WM_CHAR` from a pre-click `WM_KEYDOWN`) released onto a subsequent pass,
        // strip the already-applied prefix cleanly.
        if !self.pending_suppress.is_empty() {
            if !input.pressed
                && has_edit
                && let Some(remaining) = self.pending_suppress.strip_from_input(input)
            {
                self.frame_plan = FramePlan::OverrideEdits { events: remaining };
                return;
            }
            self.pending_suppress.clear();
        }

        if input.pressed {
            #[cfg(test)]
            let test_override = self.test_frame_override.take();

            let resolved: Option<(Vec<TextEditEvent>, Vec<TextEditEvent>, bool)> = {
                #[cfg(test)]
                {
                    match test_override {
                        Some(TestFrameOverride::Order(FramePressInputOrder::EditsBeforePress))
                            if has_edit =>
                        {
                            Some((events_from_cpui_input(input), Vec::new(), false))
                        }
                        Some(TestFrameOverride::Order(FramePressInputOrder::PressBeforeEdits))
                            if has_edit =>
                        {
                            Some((Vec::new(), events_from_cpui_input(input), false))
                        }
                        Some(TestFrameOverride::Segments(segs)) => {
                            Some((segs.pre_click, segs.post_click, true))
                        }
                        _ => resolve_native_or_default_split(
                            self.prev_focused.is_some(),
                            input,
                            has_edit,
                            native_segments,
                        ),
                    }
                }
                #[cfg(not(test))]
                {
                    resolve_native_or_default_split(
                        self.prev_focused.is_some(),
                        input,
                        has_edit,
                        native_segments,
                    )
                }
            };

            if let Some((pre_click, post_click, explicit_segments)) = resolved {
                if explicit_segments {
                    #[cfg(windows)]
                    win32_hook::commit_detached_fallbacks(newly_detached_fallbacks);
                    self.pending_suppress
                        .record_excess(&[&pre_click, &post_click], input);
                }
                self.frame_plan = FramePlan::Split {
                    pre_click,
                    post_click,
                };
                return;
            }
        }

        self.frame_plan = FramePlan::Normal;
    }

    /// Must be called once at the end of every [`cpui::App::ui`] build pass.
    pub fn end_pass(&mut self) {
        if self.pass_had_press {
            if self.pass_pressed_field != self.last_pressed_field
                || self.pass_pressed_field.is_none()
            {
                self.shadow_click_break += std::time::Duration::from_secs(1);
            }
            self.last_pressed_field = self.pass_pressed_field;
        }
        self.last_pass_pointer = self.current_pass_pointer;
        self.last_rendered_fields = std::mem::take(&mut self.pass_rendered_fields);
        // Immediately evict any shadow editor for fields no longer rendered in this pass (e.g.
        // deleted tasks/projects, switched inspector selection, or closed inline editors) so
        // deleted entities never leak `ShadowField` contexts or note buffers.
        self.shadows
            .retain(|k, _| self.last_rendered_fields.iter().any(|(rk, _)| rk == k));
        if self.shadows.capacity() > 16 && self.shadows.len() * 4 <= self.shadows.capacity() {
            self.shadows.shrink_to_fit();
        }
        if let Some(target) = self.pass_restore_focus
            && !self.pass_had_press
            && !(self.pass_ignore_stale_press && target.is_some())
        {
            self.pending_restore_focus = None;
            self.restore_blur_field = None;
        }
        self.pass_restore_focus = None;
        self.pass_restore_blur = None;
        self.pass_ignore_stale_press = false;
        self.pass_had_press = false;
        self.pass_pressed_field = None;
        self.prev_focused = self.current_focused;
        self.frame_plan = FramePlan::Normal;
        self.prev_focused_consumed_edit = false;
    }

    fn shadow_now(&self, ui: &Ui<'_>) -> Instant {
        self.shadow_epoch + ui.elapsed() + self.shadow_click_break
    }

    fn build_with_epoch<F>(
        &mut self,
        ui: &mut Ui<'_>,
        key: TextFieldKey,
        buf: &mut String,
        build: F,
    ) -> Response
    where
        F: FnOnce(&mut Ui<'_>, &mut String) -> Response,
    {
        let epoch = self.shadows.get(&key).map_or(0, |s| s.caret_epoch);
        let response = ui.key(("fovea_text_edit", key, epoch, self.restore_epoch), |ui| {
            build(ui, buf)
        });
        let rect = response.rect();
        let tracked_rect = if rect.w > 0.0 && rect.h > 0.0 {
            rect
        } else {
            self.last_rendered_rect(key).unwrap_or(rect)
        };
        self.pass_rendered_fields.push((key, tracked_rect));
        response
    }

    fn schedule_caret_sync(&mut self, key: TextFieldKey, draft: &str, scale: f32, now: Instant) {
        let Some(shadow) = self.shadows.get_mut(&key) else {
            return;
        };
        let (w, h) = (shadow.shadow_width.max(1.0), shadow.shadow_height.max(1.0));
        let Some(target) = ShadowTarget::ensure(&mut self.shadow_target, w, h, scale) else {
            return;
        };
        shadow.pending_caret_sync = shadow.probe_collapsed_caret(target, draft, now);
    }

    /// Renders a tracked `TextInput` or `Textarea` through `build`, enforcing:
    /// 1. Exact pre-click vs post-click event splitting when clicks and edits share a frame.
    /// 2. Native CPUI [`ShadowField`] execution for 100% identical grapheme clusters, Unicode BiDi
    ///    navigation, CJK soft-wrapping, pointer hit-testing/drag, and `Cut`/`Copy` clipboard
    ///    output.
    /// 3. Immediate same-frame visible caret and IME realignment after any same-frame click+edit
    ///    split or post-minimize deduplication pass.
    pub fn show<F>(
        &mut self,
        ui: &mut Ui<'_>,
        key: TextFieldKey,
        draft: &mut String,
        multiline: bool,
        build: F,
    ) -> TrackedInputOutcome
    where
        F: FnOnce(&mut Ui<'_>, &mut String) -> Response,
    {
        let spec = key.spec();
        debug_assert_eq!(
            spec.multiline_rows.is_some(),
            multiline,
            "TextFieldKey::{key:?} multiline flag mismatch"
        );
        let was_focused = self.prev_focused == Some(key);
        let before = draft.clone();

        match self.frame_plan.clone() {
            FramePlan::OverrideEdits { events } => {
                self.show_override_edits(ui, key, spec, draft, &before, was_focused, &events, build)
            }
            FramePlan::Split {
                pre_click,
                post_click,
            } => self.show_split(
                ui,
                key,
                spec,
                draft,
                &before,
                was_focused,
                &pre_click,
                &post_click,
                build,
            ),
            FramePlan::Normal => {
                self.show_normal(ui, key, spec, draft, &before, was_focused, build)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn show_override_edits<F>(
        &mut self,
        ui: &mut Ui<'_>,
        key: TextFieldKey,
        spec: TextFieldSpec,
        draft: &mut String,
        before: &str,
        was_focused: bool,
        events: &[TextEditEvent],
        build: F,
    ) -> TrackedInputOutcome
    where
        F: FnOnce(&mut Ui<'_>, &mut String) -> Response,
    {
        if let Some(restore_target) = self.pass_restore_focus {
            if restore_target != Some(key) {
                // If restoring to unfocused (`None`), bump `caret_epoch` on the pre-minimize
                // focused field so CPUI immediately drops stale `ctx.focus` and clears `ime_area`.
                if restore_target.is_none() && self.pass_restore_blur == Some(key) {
                    let shadow = self
                        .shadows
                        .entry(key)
                        .or_insert_with(|| ShadowField::new(spec, ui.theme()));
                    shadow.caret_epoch = shadow.caret_epoch.wrapping_add(1);
                    shadow.pointer_down = false;
                    shadow.authoritative = false;
                    shadow.pending_caret_sync = None;
                    shadow.pending_post_sync_align = None;
                }
                let mut scratch = before.to_string();
                let response = self.build_with_epoch(ui, key, &mut scratch, build);
                let blurred_here = self.pass_restore_blur == Some(key) && !self.pass_had_press;
                return TrackedInputOutcome {
                    response,
                    changed: false,
                    submitted: false,
                    blurred: blurred_here,
                    focused: false,
                };
            }

            // `key` is the exact post-minimize restore focus target (`restore_target == Some(key)`).
            let theme = ui.theme();
            let scale = ui.scale_factor();
            let now = self.shadow_now(ui);

            // Fast path when no new edits arrived on this pass and `!pass_had_press` and we are
            // not currently ignoring a stale `input.pressed` (when `pass_ignore_stale_press` is
            // true, CPUI's end-of-pass `if input.pressed && !focus_claimed { focus = None }` will
            // clear focus after Pass 1, so we use Pass 1's `ui.focus(&response)` to force Pass 2
            // with `input.pressed == false` and then run this fast path cleanly on Pass 2):
            // bump `caret_epoch` so `ui.focus(&response)` always targets a fresh `Id` (`!= stale
            // ctx.focus`), setting `ctx.settle = true` and aligning both visible caret & IME to
            // the shadow's exact byte offset in the same `Context::draw` call.
            if events.is_empty()
                && !self.pass_had_press
                && !self.pass_ignore_stale_press
                && self.same_elapsed_passes < 4
            {
                let probed = self.shadows.get_mut(&key).and_then(|shadow| {
                    let (w, h) = (shadow.shadow_width.max(1.0), shadow.shadow_height.max(1.0));
                    let target = ShadowTarget::ensure(&mut self.shadow_target, w, h, scale)?;
                    shadow.probe_collapsed_caret(target, draft, now)
                });
                if let Some(target_caret) = probed
                    && target_caret <= draft.len()
                    && draft.is_char_boundary(target_caret)
                {
                    if let Some(shadow) = self.shadows.get_mut(&key) {
                        shadow.pending_caret_sync = None;
                        shadow.caret_epoch = shadow.caret_epoch.wrapping_add(1);
                        shadow.pending_post_sync_align = Some(target_caret);
                    }
                    let mut prefix = draft[..target_caret].to_string();
                    let response = self.build_with_epoch(ui, key, &mut prefix, build);
                    ui.focus(&response);
                    self.current_focused = Some(key);
                    return TrackedInputOutcome {
                        response,
                        changed: false,
                        submitted: false,
                        blurred: false,
                        focused: true,
                    };
                }
            }

            let mut scratch = before.to_string();
            let response = self.build_with_epoch(ui, key, &mut scratch, build);
            ui.focus(&response);
            let raw_rect = response.rect();
            let rect = if raw_rect.w > 0.0 && raw_rect.h > 0.0 {
                raw_rect
            } else {
                self.last_rendered_rect(key).unwrap_or(raw_rect)
            };
            let step = if !events.is_empty() {
                let s =
                    self.run_shadow_events(key, spec, draft, rect, theme, scale, now, events, true);
                if let Some(clip) = s.clipboard.as_deref() {
                    ui.copy_text(clip);
                }
                s
            } else {
                self.sync_shadow_state(key, spec, draft, rect, theme, scale, now);
                ShadowStepOutcome::default()
            };
            if let Some(shadow) = self.shadows.get_mut(&key) {
                shadow.authoritative = true;
            }
            if !ui.input().down || self.pass_ignore_stale_press {
                self.schedule_caret_sync(key, draft, scale, now);
            }
            self.current_focused = Some(key);
            return TrackedInputOutcome {
                response,
                changed: *draft != before || step.changed,
                submitted: step.submitted,
                blurred: false,
                focused: true,
            };
        }

        let mut scratch = before.to_string();
        let response = self.build_with_epoch(ui, key, &mut scratch, build);
        let focused = response.focused();
        if focused {
            let rect = response.rect();
            let theme = ui.theme();
            let scale = ui.scale_factor();
            let now = self.shadow_now(ui);
            let step = if !events.is_empty() {
                let s =
                    self.run_shadow_events(key, spec, draft, rect, theme, scale, now, events, true);
                if let Some(clip) = s.clipboard.as_deref() {
                    ui.copy_text(clip);
                }
                s
            } else {
                self.sync_shadow_state(key, spec, draft, rect, theme, scale, now);
                ShadowStepOutcome::default()
            };
            if let Some(shadow) = self.shadows.get_mut(&key) {
                shadow.authoritative = true;
            }
            // The scratch pass saw CPUI's raw polluted `Input`; resync visible caret & IME on Pass 2
            // once the pointer button is not actively held down for a drag selection.
            if !ui.input().down {
                self.schedule_caret_sync(key, draft, scale, now);
            }
            self.current_focused = Some(key);
            return TrackedInputOutcome {
                response,
                changed: *draft != before || step.changed,
                submitted: step.submitted,
                blurred: false,
                focused: true,
            };
        }
        TrackedInputOutcome {
            response,
            changed: false,
            submitted: false,
            blurred: was_focused && !focused,
            focused,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn show_split<F>(
        &mut self,
        ui: &mut Ui<'_>,
        key: TextFieldKey,
        spec: TextFieldSpec,
        draft: &mut String,
        before: &str,
        was_focused: bool,
        pre_click: &[TextEditEvent],
        post_click: &[TextEditEvent],
        build: F,
    ) -> TrackedInputOutcome
    where
        F: FnOnce(&mut Ui<'_>, &mut String) -> Response,
    {
        // Always run the real widget on a scratch buffer during a split frame so CPUI lays it out,
        // computes `hovered()`/`rect()`, and updates `ctx.focus`, without corrupting `draft`.
        let mut scratch = before.to_string();
        let response = self.build_with_epoch(ui, key, &mut scratch, build);
        let clicked_this = ui.input().pressed && response.hovered();
        if clicked_this {
            self.pass_pressed_field = Some(key);
        }
        let rect = response.rect();
        let theme = ui.theme();
        let scale = ui.scale_factor();
        let now = self.shadow_now(ui);
        let pointer = ui.input().pointer;
        let released = ui.input().released;
        let down = ui.input().down;
        let shift = ui.input().shift;

        match (was_focused, clicked_this) {
            // B1: Old focused field, click landed OUTSIDE -> apply pre_click only, then blur.
            (true, false) => {
                let mut step = ShadowStepOutcome::default();
                if !pre_click.is_empty() && !self.prev_focused_consumed_edit {
                    step = self.run_shadow_events(
                        key, spec, draft, rect, theme, scale, now, pre_click, true,
                    );
                    self.prev_focused_consumed_edit = true;
                    if let Some(clip) = step.clipboard.as_deref() {
                        ui.copy_text(clip);
                    }
                }
                if let Some(shadow) = self.shadows.get_mut(&key) {
                    shadow.pointer_down = false;
                    shadow.authoritative = false;
                    shadow.pending_caret_sync = None;
                    shadow.pending_post_sync_align = None;
                }
                TrackedInputOutcome {
                    response,
                    changed: *draft != before || step.changed,
                    submitted: step.submitted,
                    blurred: true,
                    focused: false,
                }
            }
            // B2: Old focused field, click landed INSIDE the same field:
            //     1. apply pre_click without click,
            //     2. apply click without edits (places caret on updated text),
            //     3. apply post_click at the new caret,
            //     4. mark shadow authoritative and schedule same-frame visible caret/IME resync!
            (true, true) => {
                let mut any_changed = false;
                let mut any_submitted = false;
                let mut last_clip = None;
                if !pre_click.is_empty() && !self.prev_focused_consumed_edit {
                    let s1 = self.run_shadow_events(
                        key, spec, draft, rect, theme, scale, now, pre_click, true,
                    );
                    self.prev_focused_consumed_edit = true;
                    any_changed |= s1.changed;
                    any_submitted |= s1.submitted;
                    if s1.clipboard.is_some() {
                        last_clip = s1.clipboard;
                    }
                }
                self.run_shadow_pointer(
                    key, spec, draft, rect, theme, scale, now, pointer, true, released, down, shift,
                );
                if !post_click.is_empty() {
                    let s2 = self.run_shadow_events(
                        key, spec, draft, rect, theme, scale, now, post_click, true,
                    );
                    any_changed |= s2.changed;
                    any_submitted |= s2.submitted;
                    if s2.clipboard.is_some() {
                        last_clip = s2.clipboard;
                    }
                }
                if let Some(clip) = last_clip.as_deref() {
                    ui.copy_text(clip);
                }
                if let Some(shadow) = self.shadows.get_mut(&key) {
                    shadow.authoritative = true;
                    if down {
                        shadow.pending_caret_sync = None;
                        shadow.pending_post_sync_align = None;
                    }
                }
                if !down {
                    self.schedule_caret_sync(key, draft, scale, now);
                }
                self.current_focused = Some(key);
                TrackedInputOutcome {
                    response,
                    changed: *draft != before || any_changed,
                    submitted: any_submitted,
                    blurred: false,
                    focused: true,
                }
            }
            // B3: Newly clicked field:
            //     1. apply click only (clean caret placement without pre_click contamination),
            //     2. apply post_click at the newly placed caret,
            //     3. mark shadow authoritative and schedule same-frame visible caret/IME resync!
            (false, true) => {
                self.run_shadow_pointer(
                    key, spec, draft, rect, theme, scale, now, pointer, true, released, down, shift,
                );
                let mut step = ShadowStepOutcome::default();
                if !post_click.is_empty() {
                    step = self.run_shadow_events(
                        key, spec, draft, rect, theme, scale, now, post_click, true,
                    );
                    if let Some(clip) = step.clipboard.as_deref() {
                        ui.copy_text(clip);
                    }
                }
                if let Some(shadow) = self.shadows.get_mut(&key) {
                    shadow.authoritative = true;
                    if down {
                        shadow.pending_caret_sync = None;
                        shadow.pending_post_sync_align = None;
                    }
                }
                if !down {
                    self.schedule_caret_sync(key, draft, scale, now);
                }
                self.current_focused = Some(key);
                TrackedInputOutcome {
                    response,
                    changed: *draft != before || step.changed,
                    submitted: step.submitted,
                    blurred: false,
                    focused: true,
                }
            }
            // B4: Neither previously focused nor clicked on this split pass.
            (false, false) => TrackedInputOutcome {
                response,
                changed: false,
                submitted: false,
                blurred: false,
                focused: false,
            },
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn show_normal<F>(
        &mut self,
        ui: &mut Ui<'_>,
        key: TextFieldKey,
        spec: TextFieldSpec,
        draft: &mut String,
        before: &str,
        was_focused: bool,
        build: F,
    ) -> TrackedInputOutcome
    where
        F: FnOnce(&mut Ui<'_>, &mut String) -> Response,
    {
        // If external code mutated `draft` (e.g. validation rollback or programmatic update),
        // yield authoritative override and let the shadow re-sync cleanly.
        if let Some(shadow) = self.shadows.get_mut(&key)
            && shadow.authoritative
            && shadow.last_text != before
        {
            shadow.authoritative = false;
            shadow.pending_caret_sync = None;
            shadow.pending_post_sync_align = None;
        }

        let input_has_edit = has_text_edit_input(ui.input());
        let pointer_dragging = ui.input().down && ui.input().pointer != self.last_pass_pointer;
        let input_has_pointer_activity =
            ui.input().pressed || ui.input().released || pointer_dragging;
        let shadow_pointer_down = self.shadows.get(&key).is_some_and(|s| s.pointer_down);

        // C0: Same-frame visible caret & IME realignment pass (runs on Pass 2 right after a split
        // or authoritative edit, before CPUI paints!). Never bump `caret_epoch` while the pointer
        // button is held down (`input.down` or `shadow.pointer_down`), because changing the widget
        // `Id` mid-drag would break CPUI's `ctx.active` and wipe the drag anchor in `ShadowField`.
        let pending_sync = self.shadows.get(&key).and_then(|s| s.pending_caret_sync);
        if was_focused
            && !input_has_edit
            && !input_has_pointer_activity
            && !ui.input().down
            && !shadow_pointer_down
            && let Some(target_caret) = pending_sync
            && target_caret <= draft.len()
            && draft.is_char_boundary(target_caret)
        {
            if self.same_elapsed_passes >= 4 {
                // Already on CPUI's final settle pass (`MAX_PASSES = 4`): render full draft so a
                // prefix is never painted, and finish resync on the next frame.
                ui.request_repaint();
            } else {
                if let Some(shadow) = self.shadows.get_mut(&key) {
                    shadow.pending_caret_sync = None;
                    shadow.caret_epoch = shadow.caret_epoch.wrapping_add(1);
                    shadow.pending_post_sync_align = Some(target_caret);
                }
                let mut prefix = draft[..target_caret].to_string();
                let response = self.build_with_epoch(ui, key, &mut prefix, build);
                ui.focus(&response);
                self.current_focused = Some(key);
                return TrackedInputOutcome {
                    response,
                    changed: false,
                    submitted: false,
                    blurred: false,
                    focused: true,
                };
            }
        }

        let is_authoritative =
            was_focused && self.shadows.get(&key).is_some_and(|s| s.authoritative);

        // C1: Authoritative shadow path — used while this field retains an active selection or
        // unsynced caret and receives edits or pointer events.
        if is_authoritative && (input_has_edit || input_has_pointer_activity) {
            let mut scratch = before.to_string();
            let response = self.build_with_epoch(ui, key, &mut scratch, build);
            let input = ui.input();
            let clicked_this = input.pressed && response.hovered();
            if clicked_this {
                self.pass_pressed_field = Some(key);
            }
            let dragged_this =
                !input.pressed && input.down && (response.pressed() || shadow_pointer_down);
            let released_this = input.released && (response.clicked() || shadow_pointer_down);
            let effective_focused = response.focused() || clicked_this;
            let blurred = was_focused && !effective_focused;

            if !effective_focused {
                if let Some(shadow) = self.shadows.get_mut(&key) {
                    shadow.pointer_down = false;
                    shadow.authoritative = false;
                    shadow.pending_caret_sync = None;
                    shadow.pending_post_sync_align = None;
                }
                return TrackedInputOutcome {
                    response,
                    changed: false,
                    submitted: false,
                    blurred,
                    focused: false,
                };
            }

            // Preserve clearable `×` button clicks even while shadow is authoritative.
            if !input_has_edit
                && !clicked_this
                && !dragged_this
                && response.changed()
                && scratch.is_empty()
            {
                *draft = scratch;
                let rect = response.rect();
                let theme = ui.theme();
                let scale = ui.scale_factor();
                let now = self.shadow_now(ui);
                self.sync_shadow_state(key, spec, draft, rect, theme, scale, now);
                if let Some(shadow) = self.shadows.get_mut(&key) {
                    shadow.authoritative = false;
                    shadow.pending_caret_sync = None;
                    shadow.pending_post_sync_align = None;
                }
                self.current_focused = Some(key);
                return TrackedInputOutcome {
                    response,
                    changed: *draft != before,
                    submitted: false,
                    blurred: false,
                    focused: true,
                };
            }

            let rect = response.rect();
            let theme = ui.theme();
            let scale = ui.scale_factor();
            let now = self.shadow_now(ui);
            let pointer = input.pointer;
            let pressed = clicked_this;
            let released = released_this;
            let down = input.down;
            let shift = input.shift;
            let events = if input_has_edit {
                events_from_cpui_input(input)
            } else {
                Vec::new()
            };

            if clicked_this || dragged_this || released_this {
                self.run_shadow_pointer(
                    key, spec, draft, rect, theme, scale, now, pointer, pressed, released, down,
                    shift,
                );
            }
            let step = if !events.is_empty() {
                let s = self
                    .run_shadow_events(key, spec, draft, rect, theme, scale, now, &events, true);
                if let Some(clip) = s.clipboard.as_deref() {
                    ui.copy_text(clip);
                }
                s
            } else {
                ShadowStepOutcome::default()
            };

            if !down {
                self.schedule_caret_sync(key, draft, scale, now);
            }
            self.current_focused = Some(key);
            return TrackedInputOutcome {
                response,
                changed: *draft != before || step.changed,
                submitted: step.submitted,
                blurred: false,
                focused: true,
            };
        }

        // C2: Standard native CPUI path (also covers idle/scroll/hover frames and Pass 3 after a
        // C0 caret resync!).
        let response = self.build_with_epoch(ui, key, draft, build);
        let input = ui.input();
        let clicked_this = input.pressed && response.hovered();
        if clicked_this {
            self.pass_pressed_field = Some(key);
        }
        let dragged_this = !input.pressed && response.pressed() && input.down;
        let released_this = input.released
            && (response.clicked() || self.shadows.get(&key).is_some_and(|s| s.pointer_down));
        let effective_focused = response.focused() || clicked_this;
        let blurred = was_focused && !effective_focused;
        let changed = *draft != before || response.changed();
        let submitted = response.submitted();

        if effective_focused {
            let rect = response.rect();
            let theme = ui.theme();
            let post_sync_caret = self
                .shadows
                .get_mut(&key)
                .and_then(|s| s.pending_post_sync_align.take());
            if let Some(aligned_caret) = post_sync_caret {
                let scale = ui.scale_factor();
                let now = self.shadow_now(ui);
                let (w, h) = self
                    .shadows
                    .get(&key)
                    .map_or((rect.w, rect.h), |s| s.desired_dimensions(rect, &theme));
                if let Some(target) = ShadowTarget::ensure(&mut self.shadow_target, w, h, scale)
                    && let Some(shadow) = self.shadows.get_mut(&key)
                {
                    shadow.reset_to_collapsed_caret(target, draft, aligned_caret, rect, theme, now);
                }
            } else {
                let needs_layout_sync = self
                    .shadows
                    .get(&key)
                    .is_none_or(|s| s.needs_layout_sync(rect, &theme));
                let has_relevant_activity = !was_focused
                    || clicked_this
                    || dragged_this
                    || released_this
                    || input_has_edit
                    || changed
                    || needs_layout_sync;

                if has_relevant_activity {
                    let scale = ui.scale_factor();
                    let now = self.shadow_now(ui);
                    let pointer = input.pointer;
                    let down = input.down;
                    let shift = input.shift;
                    let events = if input_has_edit {
                        events_from_cpui_input(input)
                    } else {
                        Vec::new()
                    };

                    let mut shadow_buf = before.to_string();
                    self.sync_shadow_state(key, spec, &shadow_buf, rect, theme, scale, now);

                    if clicked_this || dragged_this || released_this {
                        self.run_shadow_pointer(
                            key,
                            spec,
                            &mut shadow_buf,
                            rect,
                            theme,
                            scale,
                            now,
                            pointer,
                            clicked_this,
                            released_this,
                            down,
                            shift,
                        );
                    } else if !was_focused {
                        // Focused via `ui.focus(...)`, `autofocus()`, or `Key::Tab`.
                        self.focus_shadow_without_click(
                            key,
                            spec,
                            &mut shadow_buf,
                            rect,
                            theme,
                            scale,
                            now,
                            self.prev_pass_had_tab,
                        );
                    }

                    if !events.is_empty() {
                        let _ = self.run_shadow_events(
                            key,
                            spec,
                            &mut shadow_buf,
                            rect,
                            theme,
                            scale,
                            now,
                            &events,
                            true,
                        );
                    }

                    // If external/clear/accessibility logic produced a different string, resync shadow.
                    if shadow_buf != *draft {
                        self.sync_shadow_state(key, spec, draft, rect, theme, scale, now);
                    }
                }
            }

            if response.focused() || self.current_focused.is_none() {
                self.current_focused = Some(key);
            }
        } else if blurred && let Some(shadow) = self.shadows.get_mut(&key) {
            shadow.pointer_down = false;
            shadow.authoritative = false;
            shadow.pending_caret_sync = None;
            shadow.pending_post_sync_align = None;
        }

        TrackedInputOutcome {
            response,
            changed,
            submitted,
            blurred,
            focused: effective_focused,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn sync_shadow_state(
        &mut self,
        key: TextFieldKey,
        spec: TextFieldSpec,
        text: &str,
        rect: Rect,
        theme: Theme,
        scale: f32,
        now: Instant,
    ) {
        let shadow = self
            .shadows
            .entry(key)
            .or_insert_with(|| ShadowField::new(spec, theme));
        let (w, h) = shadow.desired_dimensions(rect, &theme);
        if let Some(target) = ShadowTarget::ensure(&mut self.shadow_target, w, h, scale) {
            shadow.sync_layout_and_text(target, text, rect, theme, now);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn focus_shadow_without_click(
        &mut self,
        key: TextFieldKey,
        spec: TextFieldSpec,
        draft: &mut String,
        rect: Rect,
        theme: Theme,
        scale: f32,
        now: Instant,
        select_all: bool,
    ) {
        let shadow = self
            .shadows
            .entry(key)
            .or_insert_with(|| ShadowField::new(spec, theme));
        let (w, h) = shadow.desired_dimensions(rect, &theme);
        let Some(target) = ShadowTarget::ensure(&mut self.shadow_target, w, h, scale) else {
            return;
        };
        shadow.sync_layout_and_text(target, draft, rect, theme, now);
        shadow.ensure_focused(target, draft, now);
        if select_all {
            let _ = shadow.apply_events(
                target,
                draft,
                now,
                &[TextEditEvent::Key {
                    key: Key::SelectAll,
                    shift: false,
                }],
                true,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_shadow_pointer(
        &mut self,
        key: TextFieldKey,
        spec: TextFieldSpec,
        draft: &mut String,
        rect: Rect,
        theme: Theme,
        scale: f32,
        now: Instant,
        pointer: Option<(f32, f32)>,
        pressed: bool,
        released: bool,
        down: bool,
        shift: bool,
    ) {
        let shadow = self
            .shadows
            .entry(key)
            .or_insert_with(|| ShadowField::new(spec, theme));
        let (w, h) = shadow.desired_dimensions(rect, &theme);
        let Some(target) = ShadowTarget::ensure(&mut self.shadow_target, w, h, scale) else {
            return;
        };
        shadow.apply_pointer(
            target, draft, rect, theme, now, pointer, pressed, released, down, shift,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn run_shadow_events(
        &mut self,
        key: TextFieldKey,
        spec: TextFieldSpec,
        draft: &mut String,
        rect: Rect,
        theme: Theme,
        scale: f32,
        now: Instant,
        events: &[TextEditEvent],
        ensure_focused: bool,
    ) -> ShadowStepOutcome {
        let shadow = self
            .shadows
            .entry(key)
            .or_insert_with(|| ShadowField::new(spec, theme));
        let (w, h) = shadow.desired_dimensions(rect, &theme);
        let Some(target) = ShadowTarget::ensure(&mut self.shadow_target, w, h, scale) else {
            return ShadowStepOutcome::default();
        };
        shadow.sync_layout_and_text(target, draft, rect, theme, now);
        shadow.apply_events(target, draft, now, events, ensure_focused)
    }
}

/// Checks whether `events` starts with all text and edit keys already exposed on Pass 1 of CPUI's
/// `Input` (which may be a strict prefix of `events` when CPUI's `Input::hold_later()` held
/// trailing text/keys after a non-Space key such as `Backspace` for Pass 2).
fn native_covers_pass1(events: &[TextEditEvent], input: &Input) -> bool {
    let mut total_text = String::new();
    let mut total_keys = Vec::new();
    for ev in events {
        match ev {
            TextEditEvent::Text(s) => total_text.push_str(s),
            TextEditEvent::Key { key, .. } if is_text_edit_key(*key) => total_keys.push(*key),
            TextEditEvent::Key { .. } => {}
        }
    }
    let pass1_keys: Vec<Key> = input
        .keys
        .iter()
        .copied()
        .filter(|&k| is_text_edit_key(k))
        .collect();
    total_text.starts_with(&input.text) && total_keys.starts_with(&pass1_keys)
}

/// Reconciles Win32 `WH_GETMESSAGE` segments with CPUI's flat `Input` on a pass carrying
/// `input.pressed`.
fn resolve_native_or_default_split(
    has_prev_focused: bool,
    input: &Input,
    has_edit: bool,
    native: FrameEditSegments,
) -> Option<(Vec<TextEditEvent>, Vec<TextEditEvent>, bool)> {
    if native.saw_click {
        let pre_empty = native.pre_click.is_empty();
        let post_empty = native.post_click.is_empty();
        if !pre_empty && !post_empty {
            // True mixed pre-click + post-click frame (e.g. type 'a', click, type 'b').
            return Some((native.pre_click, native.post_click, true));
        }
        if !pre_empty && post_empty {
            // Pure pre-click (e.g. `[Backspace, 'a']` before click, where CPUI's `hold_later()`
            // held `'a'` for Pass 2!). Keep the exact Win32 chronological events and arm
            // `pending_suppress` so Pass 2 never leaks held-back pre-click characters into the
            // newly clicked field.
            if has_prev_focused && native_covers_pass1(&native.pre_click, input) {
                return Some((native.pre_click, Vec::new(), true));
            }
            if has_prev_focused && has_edit {
                return Some((events_from_cpui_input(input), Vec::new(), false));
            }
        }
        if pre_empty && !post_empty {
            if native_covers_pass1(&native.post_click, input) {
                return Some((Vec::new(), native.post_click, true));
            }
            if has_edit {
                return Some((Vec::new(), events_from_cpui_input(input), false));
            }
        }
        if has_edit && has_prev_focused {
            return Some((events_from_cpui_input(input), Vec::new(), false));
        }
        return None;
    }

    // No native click recorded (e.g. offscreen tests without explicit override): default to
    // preserving pre-click edits on the previously focused field.
    if has_prev_focused && has_edit {
        Some((events_from_cpui_input(input), Vec::new(), false))
    } else {
        None
    }
}

/// Converts CPUI's flat `Input` into [`TextEditEvent`]s in CPUI's exact `Editor::keys` order
/// (`input.text` followed by `input.keys`).
fn events_from_cpui_input(input: &Input) -> Vec<TextEditEvent> {
    let mut events = Vec::new();
    if !input.text.is_empty() {
        events.push(TextEditEvent::Text(input.text.clone()));
    }
    for &key in &input.keys {
        if is_text_edit_key(key) {
            events.push(TextEditEvent::Key {
                key,
                shift: input.shift,
            });
        }
    }
    events
}

/// Returns whether `key` is an editing, clipboard, or navigation key handled by CPUI's
/// `TextInput` / `Textarea`.
pub fn is_text_edit_key(key: Key) -> bool {
    matches!(
        key,
        Key::Backspace
            | Key::Delete
            | Key::Cut
            | Key::Copy
            | Key::SelectAll
            | Key::Left
            | Key::Right
            | Key::WordLeft
            | Key::WordRight
            | Key::Home
            | Key::End
            | Key::Up
            | Key::Down
            | Key::Enter
    )
}

/// Returns whether `input` carries queued text or any text-editing/navigation/clipboard key.
pub fn has_text_edit_input(input: &Input) -> bool {
    !input.text.is_empty() || input.keys.iter().copied().any(is_text_edit_key)
}

/// Checks whether Fovea's main desktop window on the current UI thread is currently minimized
/// (`IsIconic`). CPUI 0.1.3 (`src/app/view.rs:566, 306`) suppresses `App::ui` while minimized
/// (`0×0`), so returning `true` here lets `close_requested` drain & flush immediately instead of
/// stalling until the window is restored.
pub fn is_main_window_minimized() -> bool {
    #[cfg(windows)]
    {
        win32_hook::is_main_window_minimized()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

// ---------------------------------------------------------------------------
// Per-thread Win32 `WH_GETMESSAGE` hook for exact pre/post-click segmentation
// and minimized-close unconsumed input draining
// ---------------------------------------------------------------------------

#[cfg(windows)]
#[allow(unsafe_code)]
mod win32_hook {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::ffi::c_void;

    use cpui::Key;

    use super::{CloseInputItem, FrameEditSegments, TextEditEvent};

    type Hhook = *mut c_void;
    type Hinstance = *mut c_void;
    pub(super) type Hwnd = *mut c_void;
    type Hkl = *mut c_void;
    type Himc = *mut c_void;
    type Handle = *mut c_void;
    type Dword = u32;
    type Bool = i32;
    type Lparam = isize;
    type HookProc = unsafe extern "system" fn(code: i32, wparam: usize, lparam: isize) -> isize;
    type WndEnumProc = unsafe extern "system" fn(hwnd: Hwnd, lparam: Lparam) -> Bool;

    const WH_GETMESSAGE: i32 = 3;
    const PM_NOREMOVE_U32: u32 = 0x0000;
    const PM_REMOVE: usize = 0x0001;
    const PM_REMOVE_U32: u32 = 0x0001;
    const MK_SHIFT: usize = 0x0004;

    const WM_NULL: u32 = 0x0000;
    const WM_DESTROY: u32 = 0x0002;
    const WM_PAINT: u32 = 0x000F;
    const WM_CLOSE: u32 = 0x0010;
    const WM_QUIT: u32 = 0x0012;
    const WM_SETCURSOR: u32 = 0x0020;
    const WM_NCDESTROY: u32 = 0x0082;
    const WM_KEYFIRST: u32 = 0x0100;
    const WM_KEYDOWN: u32 = 0x0100;
    const WM_CHAR: u32 = 0x0102;
    const WM_UNICHAR: u32 = 0x0109;
    const WM_KEYLAST: u32 = 0x0109;
    const WM_IME_STARTCOMPOSITION: u32 = 0x010D;
    const WM_IME_COMPOSITION: u32 = 0x010F;
    const WM_SYSCOMMAND: u32 = 0x0112;
    const WM_MOUSEMOVE: u32 = 0x0200;
    const WM_LBUTTONDOWN: u32 = 0x0201;
    const WM_LBUTTONDBLCLK: u32 = 0x0203;
    const WM_MOUSEWHEEL: u32 = 0x020A;
    const WM_MOUSEHWHEEL: u32 = 0x020E;
    const WM_IME_CHAR: u32 = 0x0286;
    const WM_MOUSELEAVE: u32 = 0x02A3;
    const WM_APP: u32 = 0x8000;
    const WM_FOVEA_REPLAY_SENTINEL: u32 = WM_APP + 0x3F7A;
    const SC_CLOSE: usize = 0xF060;

    const MAX_DRAIN_MESSAGES: usize = 100_000;
    const MAX_DETACHED_FALLBACKS: usize = 200_000;

    const GCS_RESULTSTR: u32 = 0x0800;
    const UNICODE_NOCHAR: usize = 0xFFFF;
    const CF_UNICODETEXT: u32 = 13;

    const VK_BACK: usize = 0x08;
    const VK_RETURN: usize = 0x0D;
    const VK_SHIFT: i32 = 0x10;
    const VK_CONTROL: i32 = 0x11;
    const VK_MENU: i32 = 0x12;
    const VK_SPACE: usize = 0x20;
    const VK_END: usize = 0x23;
    const VK_HOME: usize = 0x24;
    const VK_LEFT: usize = 0x25;
    const VK_UP: usize = 0x26;
    const VK_RIGHT: usize = 0x27;
    const VK_DOWN: usize = 0x28;
    const VK_DELETE: usize = 0x2E;
    const VK_PACKET: usize = 0xE7;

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
        wparam: usize,
        lparam: isize,
        time: Dword,
        pt: Point,
    }

    impl Msg {
        const fn zeroed() -> Self {
            Self {
                hwnd: std::ptr::null_mut(),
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
        fn GlobalLock(hmem: Handle) -> *const c_void;
        fn GlobalUnlock(hmem: Handle) -> Bool;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetWindowsHookExW(
            id_hook: i32,
            lpfn: HookProc,
            hmod: Hinstance,
            dw_thread_id: Dword,
        ) -> Hhook;
        fn UnhookWindowsHookEx(hhk: Hhook) -> Bool;
        fn CallNextHookEx(hhk: Hhook, n_code: i32, wparam: usize, lparam: isize) -> isize;
        fn EnumThreadWindows(dw_thread_id: Dword, lpfn: WndEnumProc, lparam: Lparam) -> Bool;
        fn GetClassNameW(hwnd: Hwnd, lp_class_name: *mut u16, n_max_count: i32) -> i32;
        fn GetWindowTextW(hwnd: Hwnd, lp_string: *mut u16, n_max_count: i32) -> i32;
        fn IsWindow(hwnd: Hwnd) -> Bool;
        fn IsWindowVisible(hwnd: Hwnd) -> Bool;
        fn IsIconic(hwnd: Hwnd) -> Bool;
        fn GetKeyState(n_virt_key: i32) -> i16;
        fn GetKeyboardState(lp_key_state: *mut u8) -> Bool;
        fn GetKeyboardLayout(id_thread: Dword) -> Hkl;
        fn MapVirtualKeyW(u_code: u32, u_map_type: u32) -> u32;
        fn ToUnicodeEx(
            w_virt_key: u32,
            w_scan_code: u32,
            lp_key_state: *const u8,
            pwsz_buff: *mut u16,
            cch_buff: i32,
            w_flags: u32,
            dwhkl: Hkl,
        ) -> i32;
        fn PeekMessageW(
            lp_msg: *mut Msg,
            hwnd: Hwnd,
            w_msg_filter_min: u32,
            w_msg_filter_max: u32,
            w_remove_msg: u32,
        ) -> Bool;
        fn PostMessageW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> Bool;
        fn InvalidateRect(hwnd: Hwnd, lp_rect: *const c_void, b_erase: Bool) -> Bool;
        fn ValidateRect(hwnd: Hwnd, lp_rect: *const c_void) -> Bool;
        fn TranslateMessage(lp_msg: *const Msg) -> Bool;
        fn OpenClipboard(hwnd_new_owner: Hwnd) -> Bool;
        fn GetClipboardData(u_format: u32) -> Handle;
        fn CloseClipboard() -> Bool;
    }

    #[link(name = "imm32")]
    unsafe extern "system" {
        fn ImmGetContext(hwnd: Hwnd) -> Himc;
        fn ImmGetCompositionStringW(
            himc: Himc,
            dw_index: u32,
            lp_buf: *mut c_void,
            dw_buf_len: u32,
        ) -> i32;
        fn ImmReleaseContext(hwnd: Hwnd, himc: Himc) -> Bool;
    }

    struct PendingKeydown {
        scancode: u8,
        fallback_text: String,
        /// `true` when this `WM_KEYDOWN` was pumped by the external event loop (which invokes
        /// `TranslateMessage` and therefore posts a delayed `WM_CHAR`), `false` when dequeued by
        /// our non-translating minimized-close drain (where no delayed `WM_CHAR` will be synthesized).
        expect_post_take_char: bool,
    }

    /// Deduplication token for a flushed `WM_KEYDOWN` fallback so a delayed `WM_CHAR` from
    /// `TranslateMessage` updates the slot in place (if still in `timeline`, `index = Some(i)`) or
    /// is silently absorbed (if `take_timeline` already emitted the fallback, `index = None`).
    pub(super) struct FlushedFallback {
        scancode: u8,
        fallback_text: String,
        index: Option<usize>,
        expect_post_take_char: bool,
        /// `true` when this detached token came from `take_timeline_for_close` (minimized close),
        /// so if the close is rejected and the delayed `WM_CHAR` is later pumped by winit on
        /// restore, we record that char for `predrained_close` prefix stripping.
        from_minimized_close: bool,
    }

    impl FlushedFallback {
        fn matches(&self, scancode: u8, text: &str) -> bool {
            if self.scancode != 0 && scancode != 0 {
                self.scancode == scancode
            } else {
                self.fallback_text.is_empty() || self.fallback_text.eq_ignore_ascii_case(text)
            }
        }
    }

    struct HookTimelineEntry {
        item: CloseInputItem,
        /// `true` iff this item was pumped by the external event loop (winit) and therefore
        /// delivered into CPUI's `view.ctx.input`, `false` when removed directly by our
        /// minimized-close `PeekMessageW(PM_REMOVE)` drain or synthesized solely from an
        /// untranslated `WM_KEYDOWN` fallback.
        delivered_to_cpui: bool,
        /// `true` iff this entry is a provisional fallback synthesized from an externally pumped
        /// `WM_KEYDOWN` whose `TranslateMessage`-posted `WM_CHAR` has NOT arrived yet.
        /// Carried over in-place across intervening paint frames so a delayed `WM_CHAR` lands in
        /// its original pre-click slot even if a click arrives before `WM_CHAR`.
        unconfirmed_keydown: bool,
        /// Number of idle new paint frames this unconfirmed `WM_KEYDOWN` slot has survived with
        /// no `WM_CHAR` present in the Win32 queue (used to expire non-character/dead-key presses).
        stale_idle_frames: u8,
    }

    struct ThreadHookState {
        hook: Hhook,
        ref_count: usize,
        main_hwnd: Hwnd,
        draining_without_translate_depth: u32,
        suppress_hook_depth: u32,
        next_replay_sentinel: usize,
        timeline: Vec<HookTimelineEntry>,
        pending_keydown: Option<PendingKeydown>,
        flushed_fallbacks: VecDeque<FlushedFallback>,
        pending_high_surrogate: Option<u16>,
        absorbed_external_close_text: String,
        preserved_main_messages: Vec<Msg>,
        preserved_main_hwnd: Hwnd,
        saw_posted_paint: bool,
    }

    impl ThreadHookState {
        const fn new() -> Self {
            Self {
                hook: std::ptr::null_mut(),
                ref_count: 0,
                main_hwnd: std::ptr::null_mut(),
                draining_without_translate_depth: 0,
                suppress_hook_depth: 0,
                next_replay_sentinel: 1,
                timeline: Vec::new(),
                pending_keydown: None,
                flushed_fallbacks: VecDeque::new(),
                pending_high_surrogate: None,
                absorbed_external_close_text: String::new(),
                preserved_main_messages: Vec::new(),
                preserved_main_hwnd: std::ptr::null_mut(),
                saw_posted_paint: false,
            }
        }

        fn reset_frame(&mut self) {
            self.timeline.clear();
            self.pending_keydown = None;
            self.flushed_fallbacks.clear();
            self.pending_high_surrogate = None;
            self.absorbed_external_close_text.clear();
            self.preserved_main_messages.clear();
            self.preserved_main_hwnd = std::ptr::null_mut();
            self.saw_posted_paint = false;
        }

        fn push_event_with_flags(
            &mut self,
            event: TextEditEvent,
            delivered_to_cpui: bool,
            unconfirmed_keydown: bool,
        ) -> usize {
            let idx = self.timeline.len();
            self.timeline.push(HookTimelineEntry {
                item: CloseInputItem::Edit(event),
                delivered_to_cpui,
                unconfirmed_keydown,
                stale_idle_frames: 0,
            });
            idx
        }

        fn push_event(&mut self, event: TextEditEvent, delivered_to_cpui: bool) -> usize {
            self.push_event_with_flags(event, delivered_to_cpui, false)
        }

        fn push_click(&mut self, x: f32, y: f32, shift: bool, delivered_to_cpui: bool) {
            self.timeline.push(HookTimelineEntry {
                item: CloseInputItem::LeftClick {
                    x,
                    y,
                    is_logical: false,
                    shift,
                },
                delivered_to_cpui,
                unconfirmed_keydown: false,
                stale_idle_frames: 0,
            });
        }

        fn flush_pending_keydown(&mut self) {
            if let Some(pending) = self.pending_keydown.take()
                && !pending.fallback_text.is_empty()
            {
                let fallback_text = pending.fallback_text.clone();
                // Winit waits for `WM_CHAR` before emitting printable `KeyboardInput` to CPUI, so
                // an untranslated `WM_KEYDOWN` fallback has NOT been delivered to CPUI yet.
                let index = self.push_event_with_flags(
                    TextEditEvent::Text(pending.fallback_text),
                    false,
                    pending.expect_post_take_char,
                );
                self.flushed_fallbacks.push_back(FlushedFallback {
                    scancode: pending.scancode,
                    fallback_text,
                    index: Some(index),
                    expect_post_take_char: pending.expect_post_take_char,
                    from_minimized_close: false,
                });
            }
        }

        fn record_char(&mut self, scancode: u8, text: String) {
            let delivered_to_cpui = self.draining_without_translate_depth == 0;
            // Check older flushed keydown fallbacks first (FIFO) so a batch of
            // `PostMessage(WM_KEYDOWN)` followed by delayed `TranslateMessage` `WM_CHAR`s updates
            // each earlier slot in place (even across intervening paint frames and clicks!) or
            // absorbs already-emitted tokens after a lock-rejected minimized close without
            // disturbing a newer `pending_keydown`.
            if let Some(pos) = self
                .flushed_fallbacks
                .iter()
                .position(|fallback| fallback.matches(scancode, &text))
                && let Some(flushed) = self.flushed_fallbacks.remove(pos)
            {
                if let Some(index) = flushed.index {
                    if let Some(entry) = self.timeline.get_mut(index)
                        && let CloseInputItem::Edit(TextEditEvent::Text(slot)) = &mut entry.item
                    {
                        *slot = text;
                        entry.delivered_to_cpui = delivered_to_cpui;
                        entry.unconfirmed_keydown = false;
                        entry.stale_idle_frames = 0;
                    }
                } else if flushed.from_minimized_close && delivered_to_cpui {
                    // This delayed `WM_CHAR` was already applied by a lock-rejected minimized
                    // close, and winit is now delivering it to CPUI's `view.ctx.input.text`.
                    self.absorbed_external_close_text.push_str(&text);
                }
                return;
            }
            if self.pending_keydown.as_ref().is_some_and(|pending| {
                if pending.scancode != 0 && scancode != 0 {
                    pending.scancode == scancode
                } else {
                    pending.fallback_text.is_empty()
                        || pending.fallback_text.eq_ignore_ascii_case(&text)
                }
            }) {
                self.pending_keydown = None;
                self.push_event(TextEditEvent::Text(text), delivered_to_cpui);
                return;
            }
            self.flush_pending_keydown();
            self.push_event(TextEditEvent::Text(text), delivered_to_cpui);
        }

        fn take_timeline_for_close(&mut self) -> Vec<(CloseInputItem, bool)> {
            self.flush_pending_keydown();
            let timeline = std::mem::take(&mut self.timeline);
            // Retain detached deduplication tokens ONLY for `WM_KEYDOWN` messages pumped outside
            // our non-translating close drain (where `TranslateMessage` posts a delayed `WM_CHAR`).
            // That way, if a minimized close is rejected by a SQLite write lock and the delayed
            // `WM_CHAR` arrives before a direct minimized retry close, it is absorbed cleanly
            // instead of duplicating characters.
            self.flushed_fallbacks
                .retain(|fallback| fallback.expect_post_take_char);
            for fallback in &mut self.flushed_fallbacks {
                if fallback.index.is_some() {
                    fallback.index = None;
                    fallback.from_minimized_close = true;
                }
            }
            while self.flushed_fallbacks.len() > MAX_DETACHED_FALLBACKS {
                self.flushed_fallbacks.pop_front();
            }
            self.pending_high_surrogate = None;
            timeline
                .into_iter()
                .map(|entry| (entry.item, entry.delivered_to_cpui))
                .collect()
        }

        fn take_timeline_for_frame(
            &mut self,
            frame_had_press: bool,
            is_new_frame: bool,
            frame_has_cpui_input: bool,
            pending_char_in_queue: bool,
        ) -> (Vec<CloseInputItem>, Vec<FlushedFallback>) {
            #[derive(Clone, Copy)]
            enum SlotDisposition {
                Emitted,
                Carried(usize),
                Expired,
            }

            self.flush_pending_keydown();
            let timeline = std::mem::take(&mut self.timeline);
            let first_click_idx = timeline
                .iter()
                .position(|entry| matches!(entry.item, CloseInputItem::LeftClick { .. }));

            let mut emitted = Vec::with_capacity(timeline.len());
            let mut carried = Vec::new();
            let mut dispositions = Vec::with_capacity(timeline.len());

            for (idx, mut entry) in timeline.into_iter().enumerate() {
                if !entry.unconfirmed_keydown {
                    emitted.push(entry.item);
                    dispositions.push(SlotDisposition::Emitted);
                } else if frame_had_press && first_click_idx.is_some_and(|click_i| idx < click_i) {
                    // This unconfirmed `WM_KEYDOWN` occurred strictly BEFORE a click that CPUI is
                    // executing on this frame: emit it in `pre_click` now so it lands in the old
                    // focused field before focus moves, and arm a detached token if `Split` commits.
                    emitted.push(entry.item);
                    dispositions.push(SlotDisposition::Emitted);
                } else {
                    // Carry this unconfirmed `WM_KEYDOWN` slot over at the front of the next
                    // timeline so its delayed `WM_CHAR` lands in its original pre-click slot even
                    // if a paint frame and click interleave before `WM_CHAR` is dequeued.
                    if pending_char_in_queue {
                        entry.stale_idle_frames = 0;
                    } else if is_new_frame && !frame_has_cpui_input {
                        entry.stale_idle_frames = entry.stale_idle_frames.saturating_add(1);
                    }
                    if entry.stale_idle_frames >= 2 {
                        dispositions.push(SlotDisposition::Expired);
                    } else {
                        let new_idx = carried.len();
                        carried.push(entry);
                        dispositions.push(SlotDisposition::Carried(new_idx));
                    }
                }
            }

            let mut kept = VecDeque::new();
            let mut newly_detached = Vec::new();
            for mut fallback in std::mem::take(&mut self.flushed_fallbacks) {
                match fallback.index {
                    None => {
                        // Preserve already-detached tokens from an earlier minimized close or
                        // committed split frame.
                        kept.push_back(fallback);
                    }
                    Some(old_idx) => match dispositions.get(old_idx).copied() {
                        Some(SlotDisposition::Carried(new_idx)) => {
                            fallback.index = Some(new_idx);
                            kept.push_back(fallback);
                        }
                        Some(SlotDisposition::Emitted) if fallback.expect_post_take_char => {
                            fallback.index = None;
                            fallback.from_minimized_close = false;
                            newly_detached.push(fallback);
                        }
                        _ => {}
                    },
                }
            }
            self.timeline = carried;
            self.flushed_fallbacks = kept;
            self.pending_high_surrogate = None;
            (emitted, newly_detached)
        }

        fn commit_detached_fallbacks(&mut self, tokens: Vec<FlushedFallback>) {
            for token in tokens {
                self.flushed_fallbacks.push_back(token);
            }
            while self.flushed_fallbacks.len() > MAX_DETACHED_FALLBACKS {
                self.flushed_fallbacks.pop_front();
            }
        }
    }

    thread_local! {
        static STATE: RefCell<ThreadHookState> = const { RefCell::new(ThreadHookState::new()) };
    }

    pub(super) struct HookGuard {
        installed_tid: Dword,
    }

    impl HookGuard {
        pub(super) fn install() -> Option<Self> {
            // SAFETY: `GetCurrentThreadId` and `SetWindowsHookExW` are standard Win32 APIs;
            // passing `hmod = NULL` with the current thread ID installs a thread-local hook.
            let tid = unsafe { GetCurrentThreadId() };
            let installed = STATE.with(|cell| {
                let Ok(mut state) = cell.try_borrow_mut() else {
                    return false;
                };
                if state.ref_count == 0 {
                    let hook = unsafe {
                        SetWindowsHookExW(
                            WH_GETMESSAGE,
                            get_message_hook_proc,
                            std::ptr::null_mut(),
                            tid,
                        )
                    };
                    if hook.is_null() {
                        return false;
                    }
                    state.hook = hook;
                    state.main_hwnd = std::ptr::null_mut();
                    state.draining_without_translate_depth = 0;
                    state.suppress_hook_depth = 0;
                    state.reset_frame();
                }
                state.ref_count += 1;
                true
            });
            installed.then_some(Self { installed_tid: tid })
        }
    }

    impl Drop for HookGuard {
        fn drop(&mut self) {
            // SAFETY: `GetCurrentThreadId` and `UnhookWindowsHookEx` are standard Win32 APIs;
            // we only decrement/unhook when dropped on the same thread that installed the hook.
            let current_tid = unsafe { GetCurrentThreadId() };
            if current_tid != self.installed_tid {
                return;
            }
            let hook_to_remove = STATE.with(|cell| {
                let Ok(mut state) = cell.try_borrow_mut() else {
                    return std::ptr::null_mut();
                };
                if state.ref_count == 0 {
                    return std::ptr::null_mut();
                }
                state.ref_count -= 1;
                if state.ref_count == 0 && !state.hook.is_null() {
                    let hook = state.hook;
                    state.hook = std::ptr::null_mut();
                    state.main_hwnd = std::ptr::null_mut();
                    state.draining_without_translate_depth = 0;
                    state.suppress_hook_depth = 0;
                    state.reset_frame();
                    hook
                } else {
                    std::ptr::null_mut()
                }
            });
            if !hook_to_remove.is_null() {
                unsafe {
                    let _ = UnhookWindowsHookEx(hook_to_remove);
                }
            }
        }
    }

    fn utf16_eq_ascii(slice: &[u16], ascii: &str) -> bool {
        slice.len() == ascii.len()
            && slice
                .iter()
                .zip(ascii.bytes())
                .all(|(&u, b)| u == u16::from(b))
    }

    fn enumerate_fovea_main_window() -> Hwnd {
        struct SearchCtx {
            best_hwnd: Hwnd,
            best_score: u8,
        }

        unsafe extern "system" fn enum_proc(hwnd: Hwnd, lparam: Lparam) -> Bool {
            // Check class name FIRST via `GetClassNameW` (pure kernel metadata read; sends no
            // messages to arbitrary sibling/auxiliary windows on the same thread).
            let mut class_buf = [0u16; 64];
            let class_len =
                unsafe { GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32) };
            if class_len <= 0 {
                return 1;
            }
            let is_winit_class = utf16_eq_ascii(&class_buf[..class_len as usize], "Window Class");
            if !is_winit_class {
                return 1;
            }

            let visible = unsafe { IsWindowVisible(hwnd) != 0 };
            let iconic = unsafe { IsIconic(hwnd) != 0 };
            let mut title_buf = [0u16; 64];
            let title_len =
                unsafe { GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32) };
            let is_fovea_title =
                title_len > 0 && utf16_eq_ascii(&title_buf[..title_len as usize], "Fovea");

            let score = match (is_fovea_title, visible, iconic) {
                (true, true, _) => 4,
                (true, false, _) => 3,
                (false, true, _) => 2,
                (false, false, true) => 1,
                (false, false, false) => 0,
            };
            if score > 0 {
                let ctx = unsafe { &mut *(lparam as *mut SearchCtx) };
                if score > ctx.best_score {
                    ctx.best_score = score;
                    ctx.best_hwnd = hwnd;
                    if score == 4 {
                        return 0;
                    }
                }
            }
            1
        }

        let mut ctx = SearchCtx {
            best_hwnd: std::ptr::null_mut(),
            best_score: 0,
        };
        // SAFETY: Standard Win32 thread-window enumeration with stack-local `SearchCtx`.
        unsafe {
            let tid = GetCurrentThreadId();
            let _ = EnumThreadWindows(tid, enum_proc, (&mut ctx as *mut SearchCtx) as Lparam);
        }
        ctx.best_hwnd
    }

    /// Resolves and caches Fovea's main Win32 `HWND` on the current UI thread, validating that any
    /// cached handle is still a live window.
    pub(super) fn resolve_main_window_hwnd() -> Option<Hwnd> {
        let cached = STATE.with(|cell| {
            cell.try_borrow()
                .ok()
                .map_or(std::ptr::null_mut(), |state| state.main_hwnd)
        });
        if !cached.is_null() {
            // SAFETY: `IsWindow` safely validates any HWND value.
            if unsafe { IsWindow(cached) != 0 } {
                return Some(cached);
            }
            STATE.with(|cell| {
                if let Ok(mut state) = cell.try_borrow_mut()
                    && state.main_hwnd == cached
                {
                    state.main_hwnd = std::ptr::null_mut();
                }
            });
        }
        let found = enumerate_fovea_main_window();
        if found.is_null() {
            return None;
        }
        STATE.with(|cell| {
            if let Ok(mut state) = cell.try_borrow_mut() {
                state.main_hwnd = found;
            }
        });
        Some(found)
    }

    /// Locks onto Fovea's main Win32 `HWND` during visible UI passes so later minimized-close
    /// checks and queue draining stay pinned exclusively to Fovea's own window even if sibling
    /// auxiliary windows are subsequently created on the same thread. Returns `true` iff a live
    /// Win32 main window is currently observed on this thread.
    pub(super) fn observe_main_window() -> bool {
        resolve_main_window_hwnd().is_some()
    }

    /// Returns whether Fovea's own main desktop window on this thread is currently minimized.
    pub(super) fn is_main_window_minimized() -> bool {
        let Some(hwnd) = resolve_main_window_hwnd() else {
            return false;
        };
        // SAFETY: `hwnd` was just validated via `IsWindow` / `EnumThreadWindows`.
        unsafe { IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) != 0 }
    }

    #[cfg(test)]
    pub(super) fn set_main_hwnd_for_test(hwnd: Hwnd) {
        STATE.with(|cell| {
            if let Ok(mut state) = cell.try_borrow_mut() {
                state.main_hwnd = hwnd;
            }
        });
    }

    fn split_segments_from_timeline(timeline: Vec<CloseInputItem>) -> FrameEditSegments {
        let mut segments = FrameEditSegments::default();
        for item in timeline {
            match item {
                CloseInputItem::LeftClick { .. } => {
                    segments.saw_click = true;
                }
                CloseInputItem::Edit(ev) => {
                    if segments.saw_click {
                        segments.post_click.push(ev);
                    } else {
                        segments.pre_click.push(ev);
                    }
                }
            }
        }
        segments
    }

    /// Consumes and resets the current frame's observed Win32 message timeline, split at the
    /// first left-button press into pre-click and post-click edit segments, carrying over any
    /// unconfirmed `WM_KEYDOWN` fallbacks whose `WM_CHAR` has not arrived yet (unless they sit
    /// strictly before a click executed on this frame), and returning any newly-detached fallback
    /// tokens separately so callers only commit them when the fallback characters are actually
    /// applied.
    pub(super) fn take_frame_segments_with_fallbacks(
        frame_had_press: bool,
        is_new_frame: bool,
        frame_has_cpui_input: bool,
    ) -> (FrameEditSegments, Vec<FlushedFallback>) {
        let main_hwnd = STATE.with(|cell| {
            cell.try_borrow()
                .ok()
                .map_or(std::ptr::null_mut(), |state| state.main_hwnd)
        });
        let pending_char_in_queue = has_pending_char_for_hwnd(main_hwnd);
        let (timeline, newly_detached) = STATE.with(|cell| {
            let Ok(mut state) = cell.try_borrow_mut() else {
                return (Vec::new(), Vec::new());
            };
            state.take_timeline_for_frame(
                frame_had_press,
                is_new_frame,
                frame_has_cpui_input,
                pending_char_in_queue,
            )
        });
        (split_segments_from_timeline(timeline), newly_detached)
    }

    pub(super) fn commit_detached_fallbacks(tokens: Vec<FlushedFallback>) {
        if tokens.is_empty() {
            return;
        }
        STATE.with(|cell| {
            if let Ok(mut state) = cell.try_borrow_mut() {
                state.commit_detached_fallbacks(tokens);
            }
        });
    }

    pub(super) fn take_absorbed_external_close_text() -> String {
        STATE.with(|cell| {
            let Ok(mut state) = cell.try_borrow_mut() else {
                return String::new();
            };
            std::mem::take(&mut state.absorbed_external_close_text)
        })
    }

    pub(super) fn clear_absorbed_external_close_text() {
        STATE.with(|cell| {
            if let Ok(mut state) = cell.try_borrow_mut() {
                state.absorbed_external_close_text.clear();
            }
        });
    }

    #[cfg(test)]
    pub(super) fn take_frame_segments() -> FrameEditSegments {
        take_frame_segments_with_fallbacks(false, true, false).0
    }

    /// Consumes and resets the full ordered timeline of edits and left-button clicks captured
    /// since the last UI pass (used by minimized `WM_CLOSE` draining), paired with whether each
    /// item was pumped by winit (delivered to CPUI) vs drained directly from the Win32 queue.
    pub(super) fn take_close_timeline_with_cpui_flags() -> Vec<(CloseInputItem, bool)> {
        STATE.with(|cell| {
            let Ok(mut state) = cell.try_borrow_mut() else {
                return Vec::new();
            };
            state.take_timeline_for_close()
        })
    }

    #[cfg(test)]
    pub(super) fn take_close_timeline() -> Vec<CloseInputItem> {
        take_close_timeline_with_cpui_flags()
            .into_iter()
            .map(|(item, _)| item)
            .collect()
    }

    struct DrainWithoutTranslateGuard;

    impl DrainWithoutTranslateGuard {
        fn enter() -> Self {
            STATE.with(|cell| {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    state.draining_without_translate_depth =
                        state.draining_without_translate_depth.saturating_add(1);
                }
            });
            Self
        }
    }

    impl Drop for DrainWithoutTranslateGuard {
        fn drop(&mut self) {
            STATE.with(|cell| {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    state.draining_without_translate_depth =
                        state.draining_without_translate_depth.saturating_sub(1);
                }
            });
        }
    }

    struct SuppressHookGuard;

    impl SuppressHookGuard {
        fn enter() -> Self {
            STATE.with(|cell| {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    state.suppress_hook_depth = state.suppress_hook_depth.saturating_add(1);
                }
            });
            Self
        }
    }

    impl Drop for SuppressHookGuard {
        fn drop(&mut self) {
            STATE.with(|cell| {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    state.suppress_hook_depth = state.suppress_hook_depth.saturating_sub(1);
                }
            });
        }
    }

    fn next_replay_sentinel_token() -> usize {
        STATE.with(|cell| {
            let Ok(mut state) = cell.try_borrow_mut() else {
                return 1;
            };
            let token = state.next_replay_sentinel;
            let next = token.wrapping_add(1);
            state.next_replay_sentinel = if next == 0 { 1 } else { next };
            token
        })
    }

    fn has_pending_char_for_hwnd(target_hwnd: Hwnd) -> bool {
        if target_hwnd.is_null() {
            return false;
        }
        // SAFETY: Read-only `PM_NOREMOVE` probe scoped strictly to `target_hwnd` (with `IsWindow`
        // guard). `PM_NOREMOVE` never enters our `PM_REMOVE`-gated `WH_GETMESSAGE` hook body.
        unsafe {
            if IsWindow(target_hwnd) == 0 {
                return false;
            }
            let mut probe = Msg::zeroed();
            PeekMessageW(&mut probe, target_hwnd, WM_CHAR, WM_CHAR, PM_NOREMOVE_U32) != 0
        }
    }

    /// Re-posts `head_messages` strictly AHEAD of any posted messages currently sitting in
    /// `target_hwnd`'s Win32 queue (preserving exact `[Head..., Tail...]` FIFO order across both
    /// `main_hwnd` commands such as `SC_RESTORE` -> `SC_MINIMIZE` and `WS_CHILD` messages such as
    /// `WM_TIMER` -> `WM_CLOSE`) using a unique tail sentinel message (`WM_FOVEA_REPLAY_SENTINEL`).
    /// Because `PostMessageW` places the sentinel strictly behind all currently posted messages
    /// yet strictly ahead of synthesized `WM_PAINT` / `SetTimer` `WM_TIMER` notifications, low-
    /// priority synthesized notifications remain untouched.
    fn repost_ahead_of_queue(
        target_hwnd: Hwnd,
        mut head_messages: Vec<Msg>,
        skip_main_close: bool,
    ) {
        if head_messages.is_empty() {
            return;
        }
        let target_live = !target_hwnd.is_null() && unsafe { IsWindow(target_hwnd) != 0 };
        if target_live {
            let sentinel_token = next_replay_sentinel_token();
            let _suppress = SuppressHookGuard::enter();
            // SAFETY: Posting an internal `WM_APP` sentinel to a validated live HWND.
            let posted = unsafe {
                PostMessageW(target_hwnd, WM_FOVEA_REPLAY_SENTINEL, sentinel_token, 0) != 0
            };
            if posted {
                let mut peeked = Msg::zeroed();
                let mut tail_msg = Msg::zeroed();
                for _ in 0..MAX_DRAIN_MESSAGES {
                    // SAFETY: Scoped `PM_NOREMOVE` check so `WM_QUIT` is never dequeued.
                    if unsafe { PeekMessageW(&mut peeked, target_hwnd, 0, 0, PM_NOREMOVE_U32) } == 0
                        || peeked.message == WM_QUIT
                    {
                        break;
                    }
                    // SAFETY: Scoped FIFO `PM_REMOVE` under `SuppressHookGuard` up to our sentinel.
                    if unsafe { PeekMessageW(&mut tail_msg, target_hwnd, 0, 0, PM_REMOVE_U32) } == 0
                    {
                        break;
                    }
                    if tail_msg.hwnd == target_hwnd
                        && tail_msg.message == WM_FOVEA_REPLAY_SENTINEL
                        && tail_msg.wparam == sentinel_token
                    {
                        break;
                    }
                    if tail_msg.hwnd == target_hwnd && tail_msg.message == WM_FOVEA_REPLAY_SENTINEL
                    {
                        continue;
                    }
                    let is_dup_main_close = skip_main_close
                        && tail_msg.hwnd == target_hwnd
                        && (tail_msg.message == WM_CLOSE
                            || (tail_msg.message == WM_SYSCOMMAND
                                && (tail_msg.wparam & 0xFFF0) == SC_CLOSE));
                    if !is_dup_main_close {
                        head_messages.push(tail_msg);
                    }
                }
            }
        }
        for msg in head_messages {
            // SAFETY: Re-posting previously dequeued Win32 messages to live windows only.
            unsafe {
                if !msg.hwnd.is_null() && IsWindow(msg.hwnd) != 0 {
                    let _ = PostMessageW(msg.hwnd, msg.message, msg.wparam, msg.lparam);
                }
            }
        }
    }

    fn has_pending_input_for_hwnd(target_hwnd: Hwnd) -> bool {
        const INPUT_RANGES: [(u32, u32); 7] = [
            (WM_KEYDOWN, WM_KEYDOWN),
            (WM_CHAR, WM_CHAR),
            (WM_UNICHAR, WM_UNICHAR),
            (WM_IME_STARTCOMPOSITION, WM_IME_COMPOSITION),
            (WM_IME_CHAR, WM_IME_CHAR),
            (WM_LBUTTONDOWN, WM_LBUTTONDOWN),
            (WM_LBUTTONDBLCLK, WM_LBUTTONDBLCLK),
        ];
        let mut probe = Msg::zeroed();
        for (min_msg, max_msg) in INPUT_RANGES {
            // SAFETY: Read-only `PM_NOREMOVE` probe scoped strictly to `target_hwnd`.
            if unsafe { PeekMessageW(&mut probe, target_hwnd, min_msg, max_msg, PM_NOREMOVE_U32) }
                != 0
            {
                return true;
            }
        }
        false
    }

    fn should_preserve_main_message(msg: &Msg) -> bool {
        match msg.message {
            // Input messages consumed by the drain / `WH_GETMESSAGE` hook:
            WM_KEYFIRST..=WM_KEYLAST
            | WM_IME_STARTCOMPOSITION..=WM_IME_COMPOSITION
            | WM_IME_CHAR
            | WM_LBUTTONDOWN..=WM_LBUTTONDBLCLK => false,
            // Duplicate close requests on `main_hwnd` while already inside `WM_CLOSE`:
            WM_CLOSE => false,
            WM_SYSCOMMAND if (msg.wparam & 0xFFF0) == SC_CLOSE => false,
            // Ephemeral pointer/hover/scroll/cursor/no-op notifications:
            WM_NULL | WM_SETCURSOR | WM_MOUSEMOVE | WM_MOUSEWHEEL | WM_MOUSEHWHEEL
            | WM_MOUSELEAVE => false,
            // Preserve all lifecycle, window-state (`SC_RESTORE`), timer (`WM_TIMER`), command,
            // and custom application messages so a rejected close never drops them.
            _ => true,
        }
    }

    /// Re-posts any non-input main-window messages (e.g. `WM_SYSCOMMAND(SC_RESTORE)`, `WM_TIMER`)
    /// temporarily set aside while draining input ahead of a rejected minimized close, strictly
    /// ahead of any later queued messages (e.g. a trailing `SC_MINIMIZE`) in exact FIFO order.
    pub(super) fn restore_preserved_close_messages() {
        let (messages, saw_paint, target_hwnd) = STATE.with(|cell| {
            let Ok(mut state) = cell.try_borrow_mut() else {
                return (Vec::new(), false, std::ptr::null_mut());
            };
            let messages = std::mem::take(&mut state.preserved_main_messages);
            let saw_paint = std::mem::take(&mut state.saw_posted_paint);
            let target = if !state.preserved_main_hwnd.is_null() {
                state.preserved_main_hwnd
            } else {
                state.main_hwnd
            };
            state.preserved_main_hwnd = std::ptr::null_mut();
            (messages, saw_paint, target)
        });
        repost_ahead_of_queue(target_hwnd, messages, true);
        if saw_paint && !target_hwnd.is_null() {
            // SAFETY: `IsWindow` validates `target_hwnd` before `InvalidateRect`.
            unsafe {
                if IsWindow(target_hwnd) != 0 {
                    let _ = InvalidateRect(target_hwnd, std::ptr::null(), 0);
                }
            }
        }
    }

    /// Discards preserved main-window close-drain messages once closing is approved.
    pub(super) fn clear_preserved_close_messages() {
        STATE.with(|cell| {
            if let Ok(mut state) = cell.try_borrow_mut() {
                state.preserved_main_messages.clear();
                state.preserved_main_hwnd = std::ptr::null_mut();
                state.saw_posted_paint = false;
            }
        });
    }

    /// Non-blockingly drains queued input messages for Fovea's own main `HWND` in strict
    /// unfiltered FIFO order before persisting on minimized `WM_CLOSE`, leaving sibling `HWND`s
    /// completely untouched, immediately re-posting any `WS_CHILD` messages encountered ahead of
    /// input, and preserving non-input main-window messages (`SC_RESTORE`, `WM_TIMER`, etc.) for
    /// replay if closing is rejected. Returns `true` iff no pending input messages remain.
    pub(super) fn drain_pending_main_window_input_messages() -> bool {
        let Some(main_hwnd) = resolve_main_window_hwnd() else {
            // No Win32 main window exists on this thread (e.g. offscreen unit tests). Never pass
            // `NULL` to `PeekMessageW` here so unrelated thread/sibling window messages are never
            // disturbed.
            return true;
        };
        drain_pending_input_messages_for_hwnd_with_limit(main_hwnd, MAX_DRAIN_MESSAGES)
    }

    #[cfg(test)]
    pub(super) fn drain_pending_input_messages() -> bool {
        drain_pending_input_messages_for_hwnd_with_limit(std::ptr::null_mut(), MAX_DRAIN_MESSAGES)
    }

    #[cfg(test)]
    pub(super) fn drain_pending_input_messages_for_hwnd(target_hwnd: Hwnd) -> bool {
        drain_pending_input_messages_for_hwnd_with_limit(target_hwnd, MAX_DRAIN_MESSAGES)
    }

    /// Non-blockingly drains queued input belonging to `target_hwnd` in strict unfiltered FIFO
    /// order while preserving all `WS_CHILD` messages and non-input main-window messages.
    /// Returns `true` iff no pending input messages remain for `target_hwnd`.
    pub(super) fn drain_pending_input_messages_for_hwnd_with_limit(
        target_hwnd: Hwnd,
        max_messages: usize,
    ) -> bool {
        let _drain_guard = DrainWithoutTranslateGuard::enter();
        let mut peeked = Msg::zeroed();
        let mut msg = Msg::zeroed();
        let mut preserved_child_messages: Vec<Msg> = Vec::new();
        let mut child_paint_hwnds: Vec<Hwnd> = Vec::new();
        let mut preserved_main_messages: Vec<Msg> = Vec::new();
        let mut saw_posted_paint = false;
        let mut consecutive_paints = 0u32;
        let mut drained = false;

        // Always probe `has_pending_input_for_hwnd(target_hwnd)` FIRST:
        // - When no input remains, exit immediately without touching trailing `SC_RESTORE`,
        //   synthesized `InvalidateRect` `WM_PAINT`, synthesized `SetTimer` `WM_TIMER`, or
        //   `WS_CHILD` messages.
        // - When input DOES remain, dequeue from the unfiltered FIFO head (`0, 0`) so
        //   same-millisecond bursts (`[PostMessage(WM_PAINT), WM_TIMER, Key('A'), Click, Key('B')]`)
        //   preserve exact arrival order while any leading `WS_CHILD` or non-input main-window
        //   messages are preserved for replay.
        for _ in 0..max_messages {
            if !has_pending_input_for_hwnd(target_hwnd) {
                drained = true;
                break;
            }
            // SAFETY: Unfiltered `PM_NOREMOVE` scoped strictly to `target_hwnd`.
            let has_head = unsafe { PeekMessageW(&mut peeked, target_hwnd, 0, 0, PM_NOREMOVE_U32) };
            if has_head == 0 {
                drained = true;
                break;
            }
            let is_child_msg = !target_hwnd.is_null() && peeked.hwnd != target_hwnd;
            if peeked.message == WM_QUIT {
                drained = true;
                break;
            }
            if !is_child_msg && matches!(peeked.message, WM_DESTROY | WM_NCDESTROY) {
                drained = !has_pending_input_for_hwnd(target_hwnd);
                break;
            }

            // SAFETY: Unfiltered `PM_REMOVE` scoped strictly to `target_hwnd` preserves true FIFO
            // order and invokes our `WH_GETMESSAGE` hook for `target_hwnd` messages only.
            let got = unsafe { PeekMessageW(&mut msg, target_hwnd, 0, 0, PM_REMOVE_U32) };
            if got == 0 {
                drained = true;
                break;
            }

            if is_child_msg {
                if msg.message == WM_PAINT {
                    consecutive_paints += 1;
                    if consecutive_paints > 1024 {
                        // SAFETY: Defensively break out of any synthesized `WM_PAINT` loop.
                        unsafe {
                            let _ = ValidateRect(msg.hwnd, std::ptr::null());
                        }
                        if !child_paint_hwnds.contains(&msg.hwnd) {
                            child_paint_hwnds.push(msg.hwnd);
                        }
                    } else {
                        preserved_child_messages.push(msg);
                    }
                } else {
                    consecutive_paints = 0;
                    preserved_child_messages.push(msg);
                }
                continue;
            }

            if msg.message == WM_PAINT {
                // Since `has_pending_input_for_hwnd` was `true` (posted/hardware input has higher
                // Win32 priority than synthesized `WM_PAINT`), this head `WM_PAINT` is an explicit
                // `PostMessageW(WM_PAINT)` sitting ahead of queued input. Pierce through it!
                saw_posted_paint = true;
                consecutive_paints += 1;
                if consecutive_paints > 1024 {
                    // SAFETY: Defensively clear any stuck update region so we can never spin.
                    unsafe {
                        let _ = ValidateRect(msg.hwnd, std::ptr::null());
                    }
                }
                continue;
            }

            consecutive_paints = 0;
            if msg.message == WM_KEYDOWN && msg.wparam == VK_PACKET {
                // SAFETY: Standard Win32 `TranslateMessage` for `SendInput` Unicode packets.
                unsafe {
                    let _ = TranslateMessage(&msg);
                }
            } else if !target_hwnd.is_null() && should_preserve_main_message(&msg) {
                preserved_main_messages.push(msg);
            }
        }

        if !drained {
            drained = !has_pending_input_for_hwnd(target_hwnd);
        }

        // Immediately restore all `WS_CHILD` messages in strict FIFO order ahead of any trailing
        // queued child/main messages (e.g. `child WM_TIMER` ahead of trailing `child WM_CLOSE`),
        // regardless of whether `main_hwnd` ultimately closes or stays open.
        repost_ahead_of_queue(target_hwnd, preserved_child_messages, false);
        for child_hwnd in child_paint_hwnds {
            // SAFETY: `IsWindow` validates `child_hwnd` before `InvalidateRect`.
            unsafe {
                if !child_hwnd.is_null() && IsWindow(child_hwnd) != 0 {
                    let _ = InvalidateRect(child_hwnd, std::ptr::null(), 0);
                }
            }
        }

        // Stash preserved main-window messages so `handle_close_requested` replays them ahead of
        // any trailing queued messages if closing is rejected (e.g. SQLite write lock or
        // incomplete drain), or discards them on exit.
        if !preserved_main_messages.is_empty() || saw_posted_paint {
            STATE.with(|cell| {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    state
                        .preserved_main_messages
                        .extend(preserved_main_messages);
                    if !target_hwnd.is_null() {
                        state.preserved_main_hwnd = target_hwnd;
                    }
                    state.saw_posted_paint |= saw_posted_paint;
                }
            });
        }

        drained
    }

    fn read_ime_result_string(hwnd: Hwnd) -> Option<String> {
        if hwnd.is_null() {
            return None;
        }
        // SAFETY: `ImmGetContext` / `ImmGetCompositionStringW` / `ImmReleaseContext` are standard
        // read-only Win32 IMM32 queries on the message's target window.
        let himc = unsafe { ImmGetContext(hwnd) };
        if himc.is_null() {
            return None;
        }
        let byte_len =
            unsafe { ImmGetCompositionStringW(himc, GCS_RESULTSTR, std::ptr::null_mut(), 0) };
        let result = if byte_len > 0 {
            let word_len = (byte_len as usize) / 2;
            let mut buf = vec![0u16; word_len];
            let copied = unsafe {
                ImmGetCompositionStringW(
                    himc,
                    GCS_RESULTSTR,
                    buf.as_mut_ptr().cast::<c_void>(),
                    (word_len * 2) as u32,
                )
            };
            if copied > 0 {
                let count = ((copied as usize) / 2).min(buf.len());
                let text = String::from_utf16_lossy(&buf[..count]);
                (!text.is_empty()).then_some(text)
            } else {
                None
            }
        } else {
            None
        };
        unsafe {
            let _ = ImmReleaseContext(hwnd, himc);
        }
        result
    }

    fn read_clipboard_text() -> Option<String> {
        // SAFETY: Standard Win32 clipboard read; handle is locked, copied to owned UTF-8, unlocked,
        // and clipboard is always closed.
        if unsafe { OpenClipboard(std::ptr::null_mut()) } == 0 {
            return None;
        }
        let result = (|| {
            let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
            if handle.is_null() {
                return None;
            }
            let ptr = unsafe { GlobalLock(handle) }.cast::<u16>();
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while len < 1_048_576 && unsafe { *ptr.add(len) } != 0 {
                len += 1;
            }
            let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
            let raw = String::from_utf16_lossy(slice);
            unsafe {
                let _ = GlobalUnlock(handle);
            }
            if raw.is_empty() {
                None
            } else if raw.contains('\r') {
                Some(raw.replace("\r\n", "\n").replace('\r', "\n"))
            } else {
                Some(raw)
            }
        })();
        unsafe {
            let _ = CloseClipboard();
        }
        result
    }

    fn translate_vk_to_text(vk: usize, lparam: isize) -> Option<String> {
        let mut kbd_state = [0u8; 256];
        // SAFETY: `GetKeyboardState` fills the caller-provided 256-byte buffer.
        if unsafe { GetKeyboardState(kbd_state.as_mut_ptr()) } == 0 {
            return None;
        }
        let scancode = ((lparam >> 16) & 0xFF) as u32;
        let hkl = unsafe { GetKeyboardLayout(0) };
        let mut buf = [0u16; 8];
        // Bit 2 (`0x04`): do not modify keyboard dead-key state (Windows 10 1607+).
        let count = unsafe {
            ToUnicodeEx(
                vk as u32,
                scancode,
                kbd_state.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as i32,
                0x04,
                hkl,
            )
        };
        if count <= 0 {
            return None;
        }
        let text = String::from_utf16_lossy(&buf[..(count as usize).min(buf.len())]);
        if text.is_empty() || text.chars().any(char::is_control) {
            return None;
        }
        Some(text)
    }

    enum DecodedHookAction {
        None,
        LeftPress { x: f32, y: f32, shift: bool },
        Event(TextEditEvent),
        CharCodeUnit { scancode: u8, unit: u16 },
        UniChar(char),
        PrintableKeydown { scancode: u8, fallback: String },
    }

    fn decode_message(msg: &Msg) -> DecodedHookAction {
        match msg.message {
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                let raw = msg.lparam as u32;
                let x = (raw & 0xFFFF) as i16 as f32;
                let y = ((raw >> 16) & 0xFFFF) as i16 as f32;
                let shift = (msg.wparam & MK_SHIFT) != 0;
                DecodedHookAction::LeftPress { x, y, shift }
            }
            WM_IME_COMPOSITION if (msg.lparam as u32 & GCS_RESULTSTR) != 0 => {
                match read_ime_result_string(msg.hwnd) {
                    Some(text) => DecodedHookAction::Event(TextEditEvent::Text(text)),
                    None => DecodedHookAction::None,
                }
            }
            WM_CHAR | WM_IME_CHAR => {
                let code = msg.wparam;
                if (0xD800..=0xDFFF).contains(&code)
                    || (code >= 0x20 && code != 0x7F && code <= u16::MAX as usize)
                {
                    DecodedHookAction::CharCodeUnit {
                        scancode: ((msg.lparam >> 16) & 0xFF) as u8,
                        unit: code as u16,
                    }
                } else {
                    DecodedHookAction::None
                }
            }
            WM_UNICHAR => {
                if msg.wparam != UNICODE_NOCHAR
                    && msg.wparam >= 0x20
                    && msg.wparam != 0x7F
                    && let Some(ch) = char::from_u32(msg.wparam as u32)
                {
                    DecodedHookAction::UniChar(ch)
                } else {
                    DecodedHookAction::None
                }
            }
            WM_KEYDOWN => {
                // SAFETY: `GetKeyState` queries the current thread's message-queue modifier state.
                let ctrl = unsafe { GetKeyState(VK_CONTROL) } < 0;
                let alt = unsafe { GetKeyState(VK_MENU) } < 0;
                let shift = unsafe { GetKeyState(VK_SHIFT) } < 0;
                let vk = msg.wparam;
                let raw_scancode = ((msg.lparam >> 16) & 0xFF) as u8;
                let scancode = if raw_scancode != 0 {
                    raw_scancode
                } else {
                    // `PostMessageW(hwnd, WM_KEYDOWN, vk, 0)` omits the hardware scancode, while
                    // `TranslateMessage` populates the resulting `WM_CHAR`'s scancode via
                    // `MapVirtualKeyW(vk, MAPVK_VK_TO_VSC)`. Normalize here so delayed `WM_CHAR`
                    // deduplication matches `flushed_fallbacks` even when `lparam == 0`.
                    // SAFETY: Standard Win32 `MapVirtualKeyW` with `MAPVK_VK_TO_VSC = 0`.
                    (unsafe { MapVirtualKeyW(vk as u32, 0) } & 0xFF) as u8
                };

                match vk {
                    VK_BACK => DecodedHookAction::Event(TextEditEvent::Key {
                        key: Key::Backspace,
                        shift,
                    }),
                    VK_DELETE => DecodedHookAction::Event(TextEditEvent::Key {
                        key: Key::Delete,
                        shift,
                    }),
                    VK_RETURN => DecodedHookAction::Event(TextEditEvent::Key {
                        key: Key::Enter,
                        shift,
                    }),
                    VK_HOME => DecodedHookAction::Event(TextEditEvent::Key {
                        key: Key::Home,
                        shift,
                    }),
                    VK_END => DecodedHookAction::Event(TextEditEvent::Key {
                        key: Key::End,
                        shift,
                    }),
                    VK_UP => DecodedHookAction::Event(TextEditEvent::Key {
                        key: Key::Up,
                        shift,
                    }),
                    VK_DOWN => DecodedHookAction::Event(TextEditEvent::Key {
                        key: Key::Down,
                        shift,
                    }),
                    VK_LEFT => DecodedHookAction::Event(TextEditEvent::Key {
                        key: if ctrl { Key::WordLeft } else { Key::Left },
                        shift,
                    }),
                    VK_RIGHT => DecodedHookAction::Event(TextEditEvent::Key {
                        key: if ctrl { Key::WordRight } else { Key::Right },
                        shift,
                    }),
                    _ if ctrl && !alt => match vk {
                        0x41 => DecodedHookAction::Event(TextEditEvent::Key {
                            key: Key::SelectAll,
                            shift,
                        }),
                        0x43 => DecodedHookAction::Event(TextEditEvent::Key {
                            key: Key::Copy,
                            shift,
                        }),
                        0x58 => DecodedHookAction::Event(TextEditEvent::Key {
                            key: Key::Cut,
                            shift,
                        }),
                        0x56 => match read_clipboard_text() {
                            Some(clip) => DecodedHookAction::Event(TextEditEvent::Text(clip)),
                            None => DecodedHookAction::None,
                        },
                        _ => DecodedHookAction::None,
                    },
                    VK_SPACE if !ctrl && !alt => DecodedHookAction::PrintableKeydown {
                        scancode,
                        fallback: " ".to_string(),
                    },
                    _ if !ctrl
                        && !alt
                        && matches!(
                            vk,
                            0x30..=0x39
                                | 0x41..=0x5A
                                | 0x60..=0x6F
                                | 0xBA..=0xC0
                                | 0xDB..=0xDF
                                | 0xE2
                        ) =>
                    {
                        match translate_vk_to_text(vk, msg.lparam) {
                            Some(fallback) => {
                                DecodedHookAction::PrintableKeydown { scancode, fallback }
                            }
                            None => DecodedHookAction::None,
                        }
                    }
                    _ => DecodedHookAction::None,
                }
            }
            _ => DecodedHookAction::None,
        }
    }

    unsafe extern "system" fn get_message_hook_proc(
        code: i32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        if code >= 0 && (wparam & PM_REMOVE) != 0 && lparam != 0 {
            // SAFETY: Win32 guarantees `lparam` points to a valid `MSG` when `code >= 0`.
            let msg = unsafe { &*(lparam as *const Msg) };
            let (locked_main_hwnd, suppressed) = STATE.with(|cell| {
                cell.try_borrow()
                    .ok()
                    .map_or((std::ptr::null_mut(), false), |state| {
                        (state.main_hwnd, state.suppress_hook_depth > 0)
                    })
            });
            let ignore_for_other_hwnd = !locked_main_hwnd.is_null()
                && msg.hwnd != locked_main_hwnd
                && unsafe { IsWindow(locked_main_hwnd) != 0 };
            if !suppressed && msg.message != WM_FOVEA_REPLAY_SENTINEL && !ignore_for_other_hwnd {
                // Decode all Win32 queries BEFORE borrowing thread-local `STATE` for re-entrancy
                // safety.
                let action = decode_message(msg);
                match action {
                    DecodedHookAction::None => {}
                    DecodedHookAction::LeftPress { x, y, shift } => {
                        STATE.with(|cell| {
                            if let Ok(mut state) = cell.try_borrow_mut() {
                                let delivered_to_cpui = state.draining_without_translate_depth == 0;
                                state.flush_pending_keydown();
                                state.pending_high_surrogate = None;
                                state.push_click(x, y, shift, delivered_to_cpui);
                            }
                        });
                    }
                    DecodedHookAction::Event(ev) => {
                        STATE.with(|cell| {
                            if let Ok(mut state) = cell.try_borrow_mut() {
                                let delivered_to_cpui = state.draining_without_translate_depth == 0;
                                state.flush_pending_keydown();
                                state.pending_high_surrogate = None;
                                state.push_event(ev, delivered_to_cpui);
                            }
                        });
                    }
                    DecodedHookAction::PrintableKeydown { scancode, fallback } => {
                        STATE.with(|cell| {
                            if let Ok(mut state) = cell.try_borrow_mut() {
                                state.flush_pending_keydown();
                                state.pending_high_surrogate = None;
                                let expect_post_take_char =
                                    state.draining_without_translate_depth == 0;
                                state.pending_keydown = Some(PendingKeydown {
                                    scancode,
                                    fallback_text: fallback,
                                    expect_post_take_char,
                                });
                            }
                        });
                    }
                    DecodedHookAction::CharCodeUnit { scancode, unit } => {
                        STATE.with(|cell| {
                            if let Ok(mut state) = cell.try_borrow_mut() {
                                if (0xD800..=0xDBFF).contains(&unit) {
                                    state.pending_keydown = None;
                                    state.pending_high_surrogate = Some(unit);
                                } else if (0xDC00..=0xDFFF).contains(&unit) {
                                    if let Some(hi) = state.pending_high_surrogate.take()
                                        && let Ok(text) = String::from_utf16(&[hi, unit])
                                    {
                                        state.record_char(scancode, text);
                                    }
                                } else {
                                    state.pending_high_surrogate = None;
                                    if let Some(ch) = char::from_u32(u32::from(unit)) {
                                        state.record_char(scancode, ch.to_string());
                                    }
                                }
                            }
                        });
                    }
                    DecodedHookAction::UniChar(ch) => {
                        STATE.with(|cell| {
                            if let Ok(mut state) = cell.try_borrow_mut() {
                                let delivered_to_cpui = state.draining_without_translate_depth == 0;
                                state.pending_keydown = None;
                                state.pending_high_surrogate = None;
                                state.push_event(
                                    TextEditEvent::Text(ch.to_string()),
                                    delivered_to_cpui,
                                );
                            }
                        });
                    }
                }
            }
        }
        // SAFETY: Always chain to the next hook in the Win32 hook chain.
        unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use cpui::{Key, Rect, Theme};
    use uuid::Uuid;

    use super::{ShadowField, ShadowTarget, TextEditEvent, TextFieldKey};

    #[test]
    fn shadow_editor_matches_cpui_graphemes_tamil_bidi_and_cut_clipboard() {
        let theme = Theme::light();
        let mut target_slot = None;
        let target = ShadowTarget::ensure(&mut target_slot, 320.0, 120.0, 1.0).unwrap();
        let rect = Rect::new(0.0, 0.0, 300.0, 32.0);
        let now = Instant::now();

        // 1. Tamil spacing combining mark (`கி` = `\u{0B95}\u{0BBF}`): Backspace removes whole
        //    grapheme cluster leaving "ab".
        let mut tamil = "ab\u{0B95}\u{0BBF}".to_string();
        let mut shadow =
            ShadowField::new(TextFieldKey::InspectorTaskTitle(Uuid::nil()).spec(), theme);
        shadow.sync_layout_and_text(target, &tamil, rect, theme, now);
        let out = shadow.apply_events(
            target,
            &mut tamil,
            now,
            &[
                TextEditEvent::Key {
                    key: Key::End,
                    shift: false,
                },
                TextEditEvent::Key {
                    key: Key::Backspace,
                    shift: false,
                },
            ],
            true,
        );
        assert!(out.changed);
        assert_eq!(tamil, "ab");

        // 2. Cut selection emits clipboard text directly from CPUI's `FrameOutput::clipboard`.
        let mut alpha = "Alpha Beta".to_string();
        shadow.sync_layout_and_text(target, &alpha, rect, theme, now);
        let cut_out = shadow.apply_events(
            target,
            &mut alpha,
            now,
            &[
                TextEditEvent::Key {
                    key: Key::End,
                    shift: false,
                },
                TextEditEvent::Key {
                    key: Key::WordLeft,
                    shift: true,
                },
                TextEditEvent::Key {
                    key: Key::Cut,
                    shift: false,
                },
            ],
            true,
        );
        assert!(cut_out.changed);
        assert_eq!(alpha, "Alpha ");
        assert_eq!(cut_out.clipboard.as_deref(), Some("Beta"));
    }

    #[cfg(windows)]
    #[test]
    fn win32_hook_guard_installs_reference_counted_and_drains_cleanly() {
        use super::win32_hook;

        let g1 = win32_hook::HookGuard::install().expect("first hook install should succeed");
        let g2 = win32_hook::HookGuard::install().expect("nested hook install should share guard");
        let segs1 = win32_hook::take_frame_segments();
        assert!(!segs1.saw_click && segs1.pre_click.is_empty() && segs1.post_click.is_empty());
        drop(g2);
        let segs2 = win32_hook::take_frame_segments();
        assert!(!segs2.saw_click && segs2.pre_click.is_empty() && segs2.post_click.is_empty());
        drop(g1);
    }

    #[cfg(windows)]
    #[test]
    #[allow(unsafe_code)]
    fn win32_hook_segments_pre_post_click_and_deduplicates_delayed_wm_char() {
        use super::win32_hook;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentThreadId() -> u32;
        }
        #[link(name = "user32")]
        unsafe extern "system" {
            fn PostThreadMessageW(id_thread: u32, msg: u32, wparam: usize, lparam: isize) -> i32;
        }

        const WM_KEYDOWN: u32 = 0x0100;
        const WM_CHAR: u32 = 0x0102;
        const WM_LBUTTONDOWN: u32 = 0x0201;

        let _guard = win32_hook::HookGuard::install().expect("install win32 hook");
        let _ = win32_hook::take_frame_segments();
        let tid = unsafe { GetCurrentThreadId() };

        // 1. Live WH_GETMESSAGE queue: 'a' before click, WM_LBUTTONDOWN, 'b' after click.
        //    Post WM_CHAR('a') + WM_LBUTTONDOWN + WM_CHAR('b') to the current thread's queue
        //    and drain with PeekMessageW(PM_REMOVE) via a custom loop.
        #[repr(C)]
        struct RawPoint {
            x: i32,
            y: i32,
        }
        #[repr(C)]
        struct RawMsg {
            hwnd: *mut std::ffi::c_void,
            message: u32,
            wparam: usize,
            lparam: isize,
            time: u32,
            pt: RawPoint,
        }
        #[link(name = "user32")]
        unsafe extern "system" {
            fn PeekMessageW(
                lp_msg: *mut RawMsg,
                hwnd: *mut std::ffi::c_void,
                w_msg_filter_min: u32,
                w_msg_filter_max: u32,
                w_remove_msg: u32,
            ) -> i32;
        }

        // Force thread message queue creation before posting.
        let mut msg = RawMsg {
            hwnd: std::ptr::null_mut(),
            message: 0,
            wparam: 0,
            lparam: 0,
            time: 0,
            pt: RawPoint { x: 0, y: 0 },
        };
        unsafe {
            let _ = PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, 0);
            assert_ne!(PostThreadMessageW(tid, WM_CHAR, 'a' as usize, 0), 0);
            assert_ne!(PostThreadMessageW(tid, WM_LBUTTONDOWN, 1, 0), 0);
            assert_ne!(PostThreadMessageW(tid, WM_CHAR, 'b' as usize, 0), 0);
            for _ in 0..16 {
                if PeekMessageW(
                    &mut msg,
                    std::ptr::null_mut(),
                    WM_KEYDOWN,
                    WM_LBUTTONDOWN,
                    1,
                ) == 0
                {
                    break;
                }
            }
        }
        let segs = win32_hook::take_frame_segments();
        assert!(segs.saw_click, "hook must observe WM_LBUTTONDOWN");
        assert_eq!(segs.pre_click, vec![TextEditEvent::Text("a".to_string())]);
        assert_eq!(segs.post_click, vec![TextEditEvent::Text("b".to_string())]);

        // 2. Batch `WM_KEYDOWN('T','A','I','L')` drained via `drain_pending_key_messages()`
        //    (which calls `TranslateMessage`, queueing 4 delayed `WM_CHAR` messages behind them)
        //    must produce exact `"tail"` (case-insensitive to CapsLock) with zero duplication or
        //    reordering!
        unsafe {
            assert_ne!(PostThreadMessageW(tid, WM_KEYDOWN, b'T' as usize, 0), 0);
            assert_ne!(PostThreadMessageW(tid, WM_KEYDOWN, b'A' as usize, 0), 0);
            assert_ne!(PostThreadMessageW(tid, WM_KEYDOWN, b'I' as usize, 0), 0);
            assert_ne!(PostThreadMessageW(tid, WM_KEYDOWN, b'L' as usize, 0), 0);
        }
        win32_hook::drain_pending_input_messages();
        let drained = win32_hook::take_frame_segments();
        let text: String = drained
            .pre_click
            .into_iter()
            .filter_map(|e| match e {
                TextEditEvent::Text(s) => Some(s),
                TextEditEvent::Key { .. } => None,
            })
            .collect();
        assert_eq!(text.to_ascii_lowercase(), "tail");

        // 3. UTF-16 surrogate pair in WM_CHAR (😀 = U+1F600 = 0xD83D, 0xDE00).
        unsafe {
            assert_ne!(PostThreadMessageW(tid, WM_CHAR, 0xD83D, 0), 0);
            assert_ne!(PostThreadMessageW(tid, WM_CHAR, 0xDE00, 0), 0);
        }
        win32_hook::drain_pending_input_messages();
        let emoji = win32_hook::take_frame_segments();
        assert_eq!(emoji.pre_click, vec![TextEditEvent::Text("😀".to_string())]);

        // 4. Round-7 Item 1: `VK_BACK` (plus its control `WM_CHAR(0x08)`) followed by `'a'` and
        //    `WM_LBUTTONDOWN` must keep BOTH `[Backspace, Text("a")]` in `pre_click`, and
        //    `resolve_native_or_default_split` must preserve both even when CPUI's `hold_later()`
        //    held `'a'` for Pass 2 (`input.text == ""`, `input.keys == [Backspace]`).
        const VK_BACK: usize = 0x08;
        let click_lparam: isize = ((240isize & 0xFFFF) << 16) | (180isize & 0xFFFF);
        unsafe {
            assert_ne!(PostThreadMessageW(tid, WM_KEYDOWN, VK_BACK, 0), 0);
            assert_ne!(PostThreadMessageW(tid, WM_CHAR, 0x08, 0), 0);
            assert_ne!(PostThreadMessageW(tid, WM_CHAR, 'a' as usize, 0), 0);
            assert_ne!(PostThreadMessageW(tid, WM_LBUTTONDOWN, 1, click_lparam), 0);
        }
        win32_hook::drain_pending_input_messages();
        let back_segs = win32_hook::take_frame_segments();
        assert!(back_segs.saw_click);
        assert_eq!(
            back_segs.pre_click,
            vec![
                TextEditEvent::Key {
                    key: Key::Backspace,
                    shift: false,
                },
                TextEditEvent::Text("a".to_string()),
            ]
        );
        assert!(back_segs.post_click.is_empty());

        let mut pass1_input = cpui::Input::default();
        pass1_input.pressed = true;
        pass1_input.keys.push(Key::Backspace);
        let resolved = super::resolve_native_or_default_split(true, &pass1_input, true, back_segs)
            .expect("must resolve pure pre-click [Backspace, 'a'] split");
        assert_eq!(resolved.0.len(), 2);
        assert!(resolved.1.is_empty());
        assert!(
            resolved.2,
            "explicit_segments must be true so Pass 2 suppresses held-back 'a'"
        );

        // 5. Round-7 Item 2: `take_close_timeline` preserves `'a'`, `LeftClick(180, 240)`, `'b'`.
        unsafe {
            assert_ne!(PostThreadMessageW(tid, WM_CHAR, 'a' as usize, 0), 0);
            assert_ne!(PostThreadMessageW(tid, WM_LBUTTONDOWN, 1, click_lparam), 0);
            assert_ne!(PostThreadMessageW(tid, WM_CHAR, 'b' as usize, 0), 0);
        }
        win32_hook::drain_pending_input_messages();
        let timeline = win32_hook::take_close_timeline();
        assert_eq!(
            timeline,
            vec![
                super::CloseInputItem::Edit(TextEditEvent::Text("a".to_string())),
                super::CloseInputItem::LeftClick {
                    x: 180.0,
                    y: 240.0,
                    is_logical: false,
                    shift: false,
                },
                super::CloseInputItem::Edit(TextEditEvent::Text("b".to_string())),
            ]
        );

        // 6. Round-8 Item 3: Leading `WM_TIMER` or `WM_NULL` ahead of same-millisecond
        //    `[Key('A'), Click(180, 240), Key('B')]` must preserve strict unfiltered FIFO order
        //    instead of pulling both key events ahead of the click.
        const WM_NULL: u32 = 0x0000;
        const WM_CLOSE: u32 = 0x0010;
        const WM_TIMER: u32 = 0x0113;
        const WM_LBUTTONUP: u32 = 0x0202;

        // 6a. Leading `WM_TIMER` + `WM_KEYDOWN('A')` + click + `WM_KEYDOWN('B')` (repeated twice).
        for _ in 0..2 {
            unsafe {
                assert_ne!(PostThreadMessageW(tid, WM_TIMER, 1, 0), 0);
                assert_ne!(PostThreadMessageW(tid, WM_KEYDOWN, b'A' as usize, 0), 0);
                assert_ne!(PostThreadMessageW(tid, WM_LBUTTONDOWN, 1, click_lparam), 0);
                assert_ne!(PostThreadMessageW(tid, WM_LBUTTONUP, 0, click_lparam), 0);
                assert_ne!(PostThreadMessageW(tid, WM_KEYDOWN, b'B' as usize, 0), 0);
            }
            win32_hook::drain_pending_input_messages();
            let fifo_timer = win32_hook::take_close_timeline();
            assert_eq!(
                fifo_timer.len(),
                3,
                "leading WM_TIMER must yield [Key('A'), Click, Key('B')] in exact FIFO order"
            );
            match (&fifo_timer[0], &fifo_timer[1], &fifo_timer[2]) {
                (
                    super::CloseInputItem::Edit(TextEditEvent::Text(first)),
                    super::CloseInputItem::LeftClick { x, y, .. },
                    super::CloseInputItem::Edit(TextEditEvent::Text(second)),
                ) => {
                    assert_eq!(first.to_ascii_lowercase(), "a");
                    assert_eq!((*x, *y), (180.0, 240.0));
                    assert_eq!(second.to_ascii_lowercase(), "b");
                }
                other => panic!("unexpected FIFO order after leading WM_TIMER: {other:?}"),
            }
        }

        // 6b. Leading `WM_NULL` + duplicate `WM_CLOSE` + `WM_CHAR('a')` + click + `WM_CHAR('b')`.
        for _ in 0..2 {
            unsafe {
                assert_ne!(PostThreadMessageW(tid, WM_NULL, 0, 0), 0);
                assert_ne!(PostThreadMessageW(tid, WM_CLOSE, 0, 0), 0);
                assert_ne!(PostThreadMessageW(tid, WM_CHAR, 'a' as usize, 0), 0);
                assert_ne!(PostThreadMessageW(tid, WM_LBUTTONDOWN, 1, click_lparam), 0);
                assert_ne!(PostThreadMessageW(tid, WM_LBUTTONUP, 0, click_lparam), 0);
                assert_ne!(PostThreadMessageW(tid, WM_CHAR, 'b' as usize, 0), 0);
            }
            win32_hook::drain_pending_input_messages();
            let fifo_null = win32_hook::take_close_timeline();
            assert_eq!(
                fifo_null,
                vec![
                    super::CloseInputItem::Edit(TextEditEvent::Text("a".to_string())),
                    super::CloseInputItem::LeftClick {
                        x: 180.0,
                        y: 240.0,
                        is_logical: false,
                        shift: false,
                    },
                    super::CloseInputItem::Edit(TextEditEvent::Text("b".to_string())),
                ]
            );
        }
    }

    /// Round-9 Items 1-4 (Win32 real-HWND regression suite):
    /// 1. Delayed `WM_CHAR` arriving after a lock-rejected minimized `take_close_timeline()` is
    ///    absorbed cleanly instead of duplicating `'b'` on direct minimized retry close, while
    ///    subsequent real keystrokes and non-translating drains remain unaffected.
    /// 2. Leading `WM_MOUSELEAVE` / `WM_MOUSEWHEEL` / `WM_SETCURSOR` / `WM_KEYUP` messages on
    ///    `main_hwnd` do NOT stop FIFO draining before `[A, Click, B]`.
    /// 3. Sibling auxiliary `HWND` on the same Win32 thread retains 100% of its `SetTimer`
    ///    `WM_TIMER` ticks and `WM_CLOSE` teardown notices (and its input never pollutes Fovea).
    /// 4. Backlogs of 150×A (300 msgs) and 500×A (1,000 msgs) drain completely in one call; an
    ///    exhausted cap returns `drained_completely == false` without discarding trailing input.
    #[cfg(windows)]
    #[test]
    #[allow(unsafe_code)]
    fn win32_round9_minimized_close_drain_hwnd_isolation_delayed_char_and_backlog() {
        use std::ffi::c_void;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        use super::win32_hook;

        type Hwnd = *mut c_void;
        type Hinstance = *mut c_void;
        type Hicon = *mut c_void;
        type Hcursor = *mut c_void;
        type Hbrush = *mut c_void;
        type Hmenu = *mut c_void;
        type WndProc =
            unsafe extern "system" fn(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize;

        const WM_CLOSE: u32 = 0x0010;
        const WM_DESTROY: u32 = 0x0002;
        const WM_SETCURSOR: u32 = 0x0020;
        const WM_KEYDOWN: u32 = 0x0100;
        const WM_KEYUP: u32 = 0x0101;
        const WM_CHAR: u32 = 0x0102;
        const WM_TIMER: u32 = 0x0113;
        const WM_LBUTTONDOWN: u32 = 0x0201;
        const WM_LBUTTONUP: u32 = 0x0202;
        const WM_MOUSEWHEEL: u32 = 0x020A;
        const WM_MOUSEHWHEEL: u32 = 0x020E;
        const WM_MOUSELEAVE: u32 = 0x02A3;
        const PM_REMOVE: u32 = 0x0001;

        #[repr(C)]
        struct WndClassExW {
            cb_size: u32,
            style: u32,
            lpfn_wnd_proc: WndProc,
            cb_cls_extra: i32,
            cb_wnd_extra: i32,
            h_instance: Hinstance,
            h_icon: Hicon,
            h_cursor: Hcursor,
            hbr_background: Hbrush,
            lpsz_menu_name: *const u16,
            lpsz_class_name: *const u16,
            h_icon_sm: Hicon,
        }

        #[repr(C)]
        struct RawPoint {
            x: i32,
            y: i32,
        }

        #[repr(C)]
        struct RawMsg {
            hwnd: Hwnd,
            message: u32,
            wparam: usize,
            lparam: isize,
            time: u32,
            pt: RawPoint,
        }

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetModuleHandleW(lp_module_name: *const u16) -> Hinstance;
        }

        #[link(name = "user32")]
        unsafe extern "system" {
            fn RegisterClassExW(lpwcx: *const WndClassExW) -> u16;
            fn CreateWindowExW(
                dw_ex_style: u32,
                lp_class_name: *const u16,
                lp_window_name: *const u16,
                dw_style: u32,
                x: i32,
                y: i32,
                n_width: i32,
                n_height: i32,
                hwnd_parent: Hwnd,
                h_menu: Hmenu,
                h_instance: Hinstance,
                lp_param: *mut c_void,
            ) -> Hwnd;
            fn DestroyWindow(hwnd: Hwnd) -> i32;
            fn DefWindowProcW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize;
            fn PostMessageW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> i32;
            fn PeekMessageW(
                lp_msg: *mut RawMsg,
                hwnd: Hwnd,
                min: u32,
                max: u32,
                remove: u32,
            ) -> i32;
            fn TranslateMessage(lp_msg: *const RawMsg) -> i32;
            fn DispatchMessageW(lp_msg: *const RawMsg) -> isize;
            fn SetTimer(hwnd: Hwnd, id: usize, elapse_ms: u32, func: *const c_void) -> usize;
            fn KillTimer(hwnd: Hwnd, id: usize) -> i32;
            fn GetWindowLongPtrW(hwnd: Hwnd, index: i32) -> isize;
            fn SetWindowLongPtrW(hwnd: Hwnd, index: i32, new_long: isize) -> isize;
            fn IsWindow(hwnd: Hwnd) -> i32;
        }

        const GWLP_USERDATA: i32 = -21;

        struct AuxCounters {
            timer_hits: AtomicUsize,
            close_hits: AtomicUsize,
            destroy_hits: AtomicUsize,
        }

        unsafe extern "system" fn aux_wnd_proc(
            hwnd: Hwnd,
            msg: u32,
            wparam: usize,
            lparam: isize,
        ) -> isize {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const AuxCounters;
            if !ptr.is_null() {
                let counters = unsafe { &*ptr };
                match msg {
                    WM_TIMER => {
                        counters.timer_hits.fetch_add(1, Ordering::SeqCst);
                        return 0;
                    }
                    WM_CLOSE => {
                        counters.close_hits.fetch_add(1, Ordering::SeqCst);
                    }
                    WM_DESTROY => {
                        counters.destroy_hits.fetch_add(1, Ordering::SeqCst);
                        return 0;
                    }
                    _ => {}
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        struct WindowCleanup {
            main_hwnd: Hwnd,
            aux_hwnd: Hwnd,
        }
        impl Drop for WindowCleanup {
            fn drop(&mut self) {
                win32_hook::set_main_hwnd_for_test(std::ptr::null_mut());
                unsafe {
                    if !self.aux_hwnd.is_null() && IsWindow(self.aux_hwnd) != 0 {
                        let _ = KillTimer(self.aux_hwnd, 1);
                        let _ = SetWindowLongPtrW(self.aux_hwnd, GWLP_USERDATA, 0);
                        let _ = DestroyWindow(self.aux_hwnd);
                    }
                    if !self.main_hwnd.is_null() && IsWindow(self.main_hwnd) != 0 {
                        let _ = DestroyWindow(self.main_hwnd);
                    }
                }
            }
        }

        let _hook = win32_hook::HookGuard::install().expect("install win32 hook");
        let hinst = unsafe { GetModuleHandleW(std::ptr::null()) };
        let class_name: Vec<u16> = format!("FoveaR9TestWnd_{}\0", Uuid::new_v4().simple())
            .encode_utf16()
            .collect();
        let wc = WndClassExW {
            cb_size: std::mem::size_of::<WndClassExW>() as u32,
            style: 0,
            lpfn_wnd_proc: aux_wnd_proc,
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance: hinst,
            h_icon: std::ptr::null_mut(),
            h_cursor: std::ptr::null_mut(),
            hbr_background: std::ptr::null_mut(),
            lpsz_menu_name: std::ptr::null(),
            lpsz_class_name: class_name.as_ptr(),
            h_icon_sm: std::ptr::null_mut(),
        };
        assert_ne!(unsafe { RegisterClassExW(&wc) }, 0, "register test class");

        let main_title: Vec<u16> = "Main\0".encode_utf16().collect();
        let aux_title: Vec<u16> = "Aux\0".encode_utf16().collect();
        let main_hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                main_title.as_ptr(),
                0,
                0,
                0,
                100,
                100,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinst,
                std::ptr::null_mut(),
            )
        };
        let aux_hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                aux_title.as_ptr(),
                0,
                0,
                0,
                100,
                100,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinst,
                std::ptr::null_mut(),
            )
        };
        assert!(!main_hwnd.is_null() && !aux_hwnd.is_null());
        let cleanup = WindowCleanup {
            main_hwnd,
            aux_hwnd,
        };
        let counters = Box::new(AuxCounters {
            timer_hits: AtomicUsize::new(0),
            close_hits: AtomicUsize::new(0),
            destroy_hits: AtomicUsize::new(0),
        });
        unsafe {
            SetWindowLongPtrW(
                aux_hwnd,
                GWLP_USERDATA,
                (&*counters as *const AuxCounters) as isize,
            );
        }
        win32_hook::set_main_hwnd_for_test(main_hwnd);
        let _ = win32_hook::take_close_timeline();
        let click_lparam: isize = ((240isize & 0xFFFF) << 16) | (180isize & 0xFFFF);

        // --- Item 1: Delayed WM_CHAR arriving AFTER 1st minimized close take_close_timeline() ---
        // Simulate external event loop pumping `WM_KEYDOWN('A')`, `WM_LBUTTONDOWN`, `WM_KEYDOWN('B')`
        // + `TranslateMessage` (which posts `WM_CHAR('b')`), with `WM_CHAR('b')` arriving only
        // after the 1st lock-rejected `take_close_timeline()`.
        let mut raw = RawMsg {
            hwnd: std::ptr::null_mut(),
            message: 0,
            wparam: 0,
            lparam: 0,
            time: 0,
            pt: RawPoint { x: 0, y: 0 },
        };
        unsafe {
            assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'A' as usize, 0), 0);
            assert_ne!(PostMessageW(main_hwnd, WM_LBUTTONDOWN, 1, click_lparam), 0);
            assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'B' as usize, 0), 0);
            // Pump through an external loop (calling `TranslateMessage`) until `WM_KEYDOWN('B')`
            // has been dequeued and translated, leaving its synthesized `WM_CHAR('b')` sitting
            // in the queue when the 1st lock-rejected minimized close calls `take_close_timeline()`.
            let mut saw_keydown_b = false;
            for _ in 0..16 {
                assert_ne!(PeekMessageW(&mut raw, main_hwnd, 0, 0, PM_REMOVE), 0);
                let _ = TranslateMessage(&raw);
                if raw.message == WM_KEYDOWN && raw.wparam == b'B' as usize {
                    saw_keydown_b = true;
                    break;
                }
            }
            assert!(saw_keydown_b, "must dequeue WM_KEYDOWN('B')");
        }
        // 1st minimized close calls `take_close_timeline()` BEFORE those delayed `WM_CHAR`s are pumped.
        let first_close = win32_hook::take_close_timeline();
        assert_eq!(first_close.len(), 3);
        // Now (while still minimized and before 2nd close) the delayed WM_CHAR('a') & WM_CHAR('b')
        // are dequeued by the message loop / drain.
        assert!(win32_hook::drain_pending_main_window_input_messages());
        let second_close = win32_hook::take_close_timeline();
        assert!(
            second_close.is_empty(),
            "delayed WM_CHARs from 1st close must be absorbed, not duplicated on 2nd minimized close (got {second_close:?})"
        );
        // Subsequent real typing ('z', and even another 'b') must still be captured normally!
        unsafe {
            assert_ne!(PostMessageW(main_hwnd, WM_CHAR, 'z' as usize, 0), 0);
            assert_ne!(PostMessageW(main_hwnd, WM_CHAR, 'b' as usize, 0), 0);
        }
        assert!(win32_hook::drain_pending_main_window_input_messages());
        assert_eq!(
            win32_hook::take_close_timeline(),
            vec![
                super::CloseInputItem::Edit(TextEditEvent::Text("z".to_string())),
                super::CloseInputItem::Edit(TextEditEvent::Text("b".to_string())),
            ]
        );

        // Also verify non-translating drain does NOT leave ghost dedup tokens behind.
        unsafe {
            assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'B' as usize, 0), 0);
        }
        assert!(win32_hook::drain_pending_main_window_input_messages());
        assert_eq!(win32_hook::take_close_timeline().len(), 1);
        unsafe {
            assert_ne!(PostMessageW(main_hwnd, WM_CHAR, 'b' as usize, 0), 0);
        }
        assert!(win32_hook::drain_pending_main_window_input_messages());
        assert_eq!(
            win32_hook::take_close_timeline(),
            vec![super::CloseInputItem::Edit(TextEditEvent::Text(
                "b".to_string()
            ))]
        );

        // --- Item 2: Leading WM_MOUSELEAVE / WM_MOUSEWHEEL / WM_SETCURSOR ahead of [A, Click, B] ---
        for leading_msg in [WM_MOUSELEAVE, WM_MOUSEWHEEL, WM_MOUSEHWHEEL, WM_SETCURSOR] {
            unsafe {
                assert_ne!(PostMessageW(main_hwnd, leading_msg, 0, 0), 0);
                assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'A' as usize, 0), 0);
                assert_ne!(PostMessageW(main_hwnd, WM_KEYUP, b'A' as usize, 0), 0);
                assert_ne!(PostMessageW(main_hwnd, WM_LBUTTONDOWN, 1, click_lparam), 0);
                assert_ne!(PostMessageW(main_hwnd, WM_LBUTTONUP, 0, click_lparam), 0);
                assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'B' as usize, 0), 0);
                assert_ne!(PostMessageW(main_hwnd, WM_KEYUP, b'B' as usize, 0), 0);
            }
            assert!(
                win32_hook::drain_pending_main_window_input_messages(),
                "leading msg 0x{leading_msg:X} must drain completely"
            );
            let items = win32_hook::take_close_timeline();
            assert_eq!(
                items.len(),
                3,
                "leading msg 0x{leading_msg:X} must not truncate [A, Click, B] (got {items:?})"
            );
            match (&items[0], &items[1], &items[2]) {
                (
                    super::CloseInputItem::Edit(TextEditEvent::Text(a)),
                    super::CloseInputItem::LeftClick { x, y, .. },
                    super::CloseInputItem::Edit(TextEditEvent::Text(b)),
                ) => {
                    assert_eq!(a.to_ascii_lowercase(), "a");
                    assert_eq!((*x, *y), (180.0, 240.0));
                    assert_eq!(b.to_ascii_lowercase(), "b");
                }
                other => panic!("unexpected timeline after 0x{leading_msg:X}: {other:?}"),
            }
        }

        // --- Item 3: Sibling aux_hwnd SetTimer WM_TIMER & WM_CLOSE untouched by main_hwnd drain ---
        unsafe {
            assert_ne!(SetTimer(aux_hwnd, 1, 10, std::ptr::null()), 0);
        }
        std::thread::sleep(Duration::from_millis(35));
        unsafe {
            assert_ne!(PostMessageW(aux_hwnd, WM_CHAR, 'x' as usize, 0), 0);
            assert_ne!(PostMessageW(aux_hwnd, WM_CLOSE, 0, 0), 0);
            assert_ne!(PostMessageW(main_hwnd, WM_MOUSELEAVE, 0, 0), 0);
            assert_ne!(PostMessageW(main_hwnd, WM_CHAR, 'a' as usize, 0), 0);
            assert_ne!(PostMessageW(main_hwnd, WM_LBUTTONDOWN, 1, click_lparam), 0);
            assert_ne!(PostMessageW(main_hwnd, WM_CHAR, 'b' as usize, 0), 0);
        }
        assert!(win32_hook::drain_pending_main_window_input_messages());
        let main_only = win32_hook::take_close_timeline();
        assert_eq!(
            main_only,
            vec![
                super::CloseInputItem::Edit(TextEditEvent::Text("a".to_string())),
                super::CloseInputItem::LeftClick {
                    x: 180.0,
                    y: 240.0,
                    is_logical: false,
                    shift: false,
                },
                super::CloseInputItem::Edit(TextEditEvent::Text("b".to_string())),
            ],
            "main_hwnd drain must capture main_hwnd only and ignore sibling aux_hwnd input"
        );
        // Now pump aux_hwnd's own queue: its WM_TIMER must fire before WM_CLOSE destroys it!
        // First dispatch WM_TIMER specifically if needed, or pump all aux_hwnd messages (note:
        // posted WM_CLOSE has higher priority than synthesized WM_TIMER in Win32, so verify
        // WM_TIMER first before WM_CLOSE destroys aux_hwnd, just like separate timer & close probes!).
        unsafe {
            let mut timer_msg = RawMsg {
                hwnd: std::ptr::null_mut(),
                message: 0,
                wparam: 0,
                lparam: 0,
                time: 0,
                pt: RawPoint { x: 0, y: 0 },
            };
            assert_ne!(
                PeekMessageW(&mut timer_msg, aux_hwnd, WM_TIMER, WM_TIMER, PM_REMOVE),
                0,
                "sibling aux_hwnd SetTimer WM_TIMER must remain untouched after main_hwnd drain"
            );
            let _ = DispatchMessageW(&timer_msg);
            let _ = KillTimer(aux_hwnd, 1);

            for _ in 0..32 {
                if PeekMessageW(&mut raw, aux_hwnd, 0, 0, PM_REMOVE) == 0 {
                    break;
                }
                let _ = DispatchMessageW(&raw);
            }
        }
        assert!(
            counters.timer_hits.load(Ordering::SeqCst) >= 1,
            "aux_hwnd must receive its SetTimer WM_TIMER callback"
        );
        assert_eq!(
            counters.close_hits.load(Ordering::SeqCst),
            1,
            "aux_hwnd must receive its posted WM_CLOSE"
        );
        assert_eq!(
            counters.destroy_hits.load(Ordering::SeqCst),
            1,
            "aux_hwnd must be destroyed by DefWindowProcW on WM_CLOSE"
        );
        assert_eq!(unsafe { IsWindow(aux_hwnd) }, 0);

        // --- Item 4: >256 message backlog (150xA = 300 msgs, 500xA = 1000 msgs) & cap safety ---
        for key_count in [150usize, 500usize] {
            unsafe {
                for _ in 0..key_count {
                    assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'A' as usize, 0), 0);
                    assert_ne!(PostMessageW(main_hwnd, WM_KEYUP, b'A' as usize, 0), 0);
                }
            }
            assert!(
                win32_hook::drain_pending_main_window_input_messages(),
                "{key_count} keystrokes ({} msgs) must drain completely",
                key_count * 2
            );
            let drained = win32_hook::take_close_timeline();
            let collected: String = drained
                .into_iter()
                .filter_map(|item| match item {
                    super::CloseInputItem::Edit(TextEditEvent::Text(s)) => Some(s),
                    _ => None,
                })
                .collect();
            assert_eq!(
                collected.len(),
                key_count,
                "all {key_count} keystrokes must be preserved with zero truncation"
            );
            assert!(collected.chars().all(|c| c.eq_ignore_ascii_case(&'a')));
        }

        // Verify incomplete drain cap returns `false` and preserves remaining queued messages.
        unsafe {
            for _ in 0..20 {
                assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'A' as usize, 0), 0);
                assert_ne!(PostMessageW(main_hwnd, WM_KEYUP, b'A' as usize, 0), 0);
            }
        }
        assert!(
            !win32_hook::drain_pending_input_messages_for_hwnd_with_limit(main_hwnd, 10),
            "hitting drain cap while messages remain must return drained_completely == false"
        );
        let first_half = win32_hook::take_close_timeline();
        assert_eq!(first_half.len(), 5);
        assert!(
            win32_hook::drain_pending_input_messages_for_hwnd(main_hwnd),
            "follow-up drain must empty remaining 30 messages and return true"
        );
        let second_half = win32_hook::take_close_timeline();
        assert_eq!(second_half.len(), 15);

        drop(cleanup);
    }

    /// Round-10 Items 2-6 (Win32 real-HWND regression suite):
    /// - Item 2 (queue layer): 17 and 50 leading posted `WM_TIMER` messages ahead of `'8'` drain
    ///   completely in one pass (no premature 16-timer cutoff), while `restore_preserved_close_messages`
    ///   re-posts them when closing is rejected.
    /// - Item 3: 257 and 500 alternating `A`/`B` delayed `WM_CHAR`s deduplicate 1:1 with zero
    ///   truncation or overflow duplication.
    /// - Item 4: Leading explicit `PostMessageW(main_hwnd, WM_PAINT, 0, 0)` before `[A, Click, B]`
    ///   is pierced so all three events drain in FIFO order; `InvalidateRect` control also passes.
    /// - Item 5: A normal UI draw frame (`take_frame_segments_with_fallbacks` without committing
    ///   detached tokens) landing between `WM_KEYDOWN` and `TranslateMessage`'s `WM_CHAR` never
    ///   swallows the real `WM_CHAR` (verified 3/3 runs).
    /// - Item 6: Queued `WM_SYSCOMMAND(SC_RESTORE)` (both after `WM_CLOSE` and ahead of input),
    ///   `main_hwnd`'s `SetTimer` `WM_TIMER`, and a real `WS_CHILD` window's `SetTimer` `WM_TIMER`
    ///   and `WM_CLOSE` are all preserved and delivered intact.
    #[cfg(windows)]
    #[test]
    #[allow(unsafe_code)]
    fn win32_round10_timers_dedup_posted_paint_frame_boundary_sc_restore_and_ws_child() {
        use std::ffi::c_void;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        use super::win32_hook;

        type Hwnd = *mut c_void;
        type Hinstance = *mut c_void;
        type Hicon = *mut c_void;
        type Hcursor = *mut c_void;
        type Hbrush = *mut c_void;
        type Hmenu = *mut c_void;
        type WndProc =
            unsafe extern "system" fn(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize;

        const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
        const WS_CHILD: u32 = 0x4000_0000;
        const SW_SHOWMINNOACTIVE: i32 = 7;
        const WM_DESTROY: u32 = 0x0002;
        const WM_PAINT: u32 = 0x000F;
        const WM_CLOSE: u32 = 0x0010;
        const WM_KEYDOWN: u32 = 0x0100;
        const WM_KEYUP: u32 = 0x0101;
        const WM_CHAR: u32 = 0x0102;
        const WM_SYSCOMMAND: u32 = 0x0112;
        const WM_TIMER: u32 = 0x0113;
        const WM_LBUTTONDOWN: u32 = 0x0201;
        const WM_LBUTTONUP: u32 = 0x0202;
        const SC_RESTORE: usize = 0xF120;
        const PM_REMOVE: u32 = 0x0001;
        const GWLP_USERDATA: i32 = -21;

        #[repr(C)]
        struct WndClassExW {
            cb_size: u32,
            style: u32,
            lpfn_wnd_proc: WndProc,
            cb_cls_extra: i32,
            cb_wnd_extra: i32,
            h_instance: Hinstance,
            h_icon: Hicon,
            h_cursor: Hcursor,
            hbr_background: Hbrush,
            lpsz_menu_name: *const u16,
            lpsz_class_name: *const u16,
            h_icon_sm: Hicon,
        }

        #[repr(C)]
        struct RawPoint {
            x: i32,
            y: i32,
        }

        #[repr(C)]
        struct RawMsg {
            hwnd: Hwnd,
            message: u32,
            wparam: usize,
            lparam: isize,
            time: u32,
            pt: RawPoint,
        }

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetModuleHandleW(lp_module_name: *const u16) -> Hinstance;
        }

        #[link(name = "user32")]
        unsafe extern "system" {
            fn RegisterClassExW(lpwcx: *const WndClassExW) -> u16;
            fn CreateWindowExW(
                dw_ex_style: u32,
                lp_class_name: *const u16,
                lp_window_name: *const u16,
                dw_style: u32,
                x: i32,
                y: i32,
                n_width: i32,
                n_height: i32,
                hwnd_parent: Hwnd,
                h_menu: Hmenu,
                h_instance: Hinstance,
                lp_param: *mut c_void,
            ) -> Hwnd;
            fn DestroyWindow(hwnd: Hwnd) -> i32;
            fn DefWindowProcW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize;
            fn PostMessageW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> i32;
            fn PeekMessageW(
                lp_msg: *mut RawMsg,
                hwnd: Hwnd,
                min: u32,
                max: u32,
                remove: u32,
            ) -> i32;
            fn TranslateMessage(lp_msg: *const RawMsg) -> i32;
            fn DispatchMessageW(lp_msg: *const RawMsg) -> isize;
            fn ShowWindow(hwnd: Hwnd, cmd_show: i32) -> i32;
            fn IsIconic(hwnd: Hwnd) -> i32;
            fn InvalidateRect(hwnd: Hwnd, lp_rect: *const c_void, b_erase: i32) -> i32;
            fn GetUpdateRect(hwnd: Hwnd, lp_rect: *mut c_void, b_erase: i32) -> i32;
            fn SetTimer(hwnd: Hwnd, id: usize, elapse_ms: u32, func: *const c_void) -> usize;
            fn KillTimer(hwnd: Hwnd, id: usize) -> i32;
            fn GetWindowLongPtrW(hwnd: Hwnd, index: i32) -> isize;
            fn SetWindowLongPtrW(hwnd: Hwnd, index: i32, new_long: isize) -> isize;
            fn IsWindow(hwnd: Hwnd) -> i32;
            fn RegisterWindowMessageW(lp_string: *const u16) -> u32;
        }

        struct ProbeCounters {
            timer_hits: AtomicUsize,
            close_hits: AtomicUsize,
            destroy_hits: AtomicUsize,
        }

        unsafe extern "system" fn probe_wnd_proc(
            hwnd: Hwnd,
            msg: u32,
            wparam: usize,
            lparam: isize,
        ) -> isize {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const ProbeCounters;
            if !ptr.is_null() {
                let counters = unsafe { &*ptr };
                match msg {
                    WM_TIMER => {
                        counters.timer_hits.fetch_add(1, Ordering::SeqCst);
                        return 0;
                    }
                    WM_CLOSE => {
                        counters.close_hits.fetch_add(1, Ordering::SeqCst);
                    }
                    WM_DESTROY => {
                        counters.destroy_hits.fetch_add(1, Ordering::SeqCst);
                        return 0;
                    }
                    _ => {}
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        struct Cleanup {
            main_hwnd: Hwnd,
            child_hwnd: Hwnd,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                win32_hook::clear_preserved_close_messages();
                win32_hook::clear_absorbed_external_close_text();
                win32_hook::set_main_hwnd_for_test(std::ptr::null_mut());
                unsafe {
                    if !self.child_hwnd.is_null() && IsWindow(self.child_hwnd) != 0 {
                        let _ = KillTimer(self.child_hwnd, 1);
                        let _ = SetWindowLongPtrW(self.child_hwnd, GWLP_USERDATA, 0);
                        let _ = DestroyWindow(self.child_hwnd);
                    }
                    if !self.main_hwnd.is_null() && IsWindow(self.main_hwnd) != 0 {
                        let _ = KillTimer(self.main_hwnd, 1);
                        let _ = SetWindowLongPtrW(self.main_hwnd, GWLP_USERDATA, 0);
                        let _ = DestroyWindow(self.main_hwnd);
                    }
                }
            }
        }

        let _hook = win32_hook::HookGuard::install().expect("install win32 hook");
        let hinst = unsafe { GetModuleHandleW(std::ptr::null()) };
        let class_name: Vec<u16> = format!("FoveaR10TestWnd_{}\0", Uuid::new_v4().simple())
            .encode_utf16()
            .collect();
        let wc = WndClassExW {
            cb_size: std::mem::size_of::<WndClassExW>() as u32,
            style: 0,
            lpfn_wnd_proc: probe_wnd_proc,
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance: hinst,
            h_icon: std::ptr::null_mut(),
            h_cursor: std::ptr::null_mut(),
            hbr_background: std::ptr::null_mut(),
            lpsz_menu_name: std::ptr::null(),
            lpsz_class_name: class_name.as_ptr(),
            h_icon_sm: std::ptr::null_mut(),
        };
        assert_ne!(unsafe { RegisterClassExW(&wc) }, 0, "register test class");

        let main_title: Vec<u16> = "MainR10\0".encode_utf16().collect();
        let child_title: Vec<u16> = "ChildR10\0".encode_utf16().collect();
        let main_hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                main_title.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                200,
                200,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinst,
                std::ptr::null_mut(),
            )
        };
        assert!(!main_hwnd.is_null());
        let child_hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                child_title.as_ptr(),
                WS_CHILD,
                0,
                0,
                80,
                80,
                main_hwnd,
                std::ptr::null_mut(),
                hinst,
                std::ptr::null_mut(),
            )
        };
        assert!(!child_hwnd.is_null());
        let cleanup = Cleanup {
            main_hwnd,
            child_hwnd,
        };

        let main_counters = Box::new(ProbeCounters {
            timer_hits: AtomicUsize::new(0),
            close_hits: AtomicUsize::new(0),
            destroy_hits: AtomicUsize::new(0),
        });
        let child_counters = Box::new(ProbeCounters {
            timer_hits: AtomicUsize::new(0),
            close_hits: AtomicUsize::new(0),
            destroy_hits: AtomicUsize::new(0),
        });
        unsafe {
            SetWindowLongPtrW(
                main_hwnd,
                GWLP_USERDATA,
                (&*main_counters as *const ProbeCounters) as isize,
            );
            SetWindowLongPtrW(
                child_hwnd,
                GWLP_USERDATA,
                (&*child_counters as *const ProbeCounters) as isize,
            );
        }
        win32_hook::set_main_hwnd_for_test(main_hwnd);
        let _ = win32_hook::take_close_timeline();
        let click_lparam: isize = ((240isize & 0xFFFF) << 16) | (180isize & 0xFFFF);
        let mut raw = RawMsg {
            hwnd: std::ptr::null_mut(),
            message: 0,
            wparam: 0,
            lparam: 0,
            time: 0,
            pt: RawPoint { x: 0, y: 0 },
        };

        // --- Item 2 (queue layer): 17 and 50 leading posted WM_TIMERs ahead of '8' ---
        for timer_count in [17usize, 50usize] {
            main_counters.timer_hits.store(0, Ordering::SeqCst);
            unsafe {
                for id in 1..=timer_count {
                    assert_ne!(PostMessageW(main_hwnd, WM_TIMER, id, 0), 0);
                }
                assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'8' as usize, 0), 0);
            }
            assert!(
                win32_hook::drain_pending_main_window_input_messages(),
                "{timer_count} leading WM_TIMER messages must not truncate trailing '8'"
            );
            let timeline = win32_hook::take_close_timeline();
            assert_eq!(
                timeline,
                vec![super::CloseInputItem::Edit(TextEditEvent::Text(
                    "8".to_string()
                ))],
                "trailing '8' behind {timer_count} WM_TIMERs must be captured in full"
            );
            // Simulating rejected close replays all preserved WM_TIMERs back to main_hwnd!
            win32_hook::restore_preserved_close_messages();
            unsafe {
                while PeekMessageW(&mut raw, main_hwnd, WM_TIMER, WM_TIMER, PM_REMOVE) != 0 {
                    let _ = DispatchMessageW(&raw);
                }
            }
            assert_eq!(
                main_counters.timer_hits.load(Ordering::SeqCst),
                timer_count,
                "all {timer_count} preserved posted WM_TIMERs must be delivered on close rejection"
            );
        }

        // --- Item 3: 257 and 500 alternating A/B delayed WM_CHAR dedup (>256 cap removed) ---
        for count in [257usize, 500usize] {
            unsafe {
                for i in 0..count {
                    let vk = if i % 2 == 0 { b'A' } else { b'B' } as usize;
                    assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, vk, 0), 0);
                }
                // External loop pumps all `WM_KEYDOWN`s and calls `TranslateMessage` (which posts
                // delayed `WM_CHAR`s to the tail of the queue), stopping before those `WM_CHAR`s.
                let mut pumped_keydowns = 0usize;
                while pumped_keydowns < count {
                    assert_ne!(
                        PeekMessageW(&mut raw, main_hwnd, WM_KEYDOWN, WM_KEYDOWN, PM_REMOVE),
                        0
                    );
                    let _ = TranslateMessage(&raw);
                    pumped_keydowns += 1;
                }
            }
            let first = win32_hook::take_close_timeline();
            assert_eq!(
                first.len(),
                count,
                "1st close must capture all {count} keys"
            );
            assert!(win32_hook::drain_pending_main_window_input_messages());
            let second = win32_hook::take_close_timeline();
            assert!(
                second.is_empty(),
                "count={count}: all {count} delayed WM_CHARs must be deduplicated cleanly (got {} extras)",
                second.len()
            );
            win32_hook::clear_preserved_close_messages();
        }

        // --- Item 4: Explicit leading PostMessageW(WM_PAINT) before [A, Click, B] + InvalidateRect control ---
        unsafe {
            assert_ne!(PostMessageW(main_hwnd, WM_PAINT, 0, 0), 0);
            assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'A' as usize, 0), 0);
            assert_ne!(PostMessageW(main_hwnd, WM_LBUTTONDOWN, 1, click_lparam), 0);
            assert_ne!(PostMessageW(main_hwnd, WM_LBUTTONUP, 0, click_lparam), 0);
            assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'B' as usize, 0), 0);
        }
        assert!(
            win32_hook::drain_pending_main_window_input_messages(),
            "leading PostMessage(WM_PAINT) must be pierced to drain [A, Click, B]"
        );
        let after_posted_paint = win32_hook::take_close_timeline();
        assert_eq!(after_posted_paint.len(), 3);
        match (
            &after_posted_paint[0],
            &after_posted_paint[1],
            &after_posted_paint[2],
        ) {
            (
                super::CloseInputItem::Edit(TextEditEvent::Text(a)),
                super::CloseInputItem::LeftClick { x, y, .. },
                super::CloseInputItem::Edit(TextEditEvent::Text(b)),
            ) => {
                assert_eq!(a.to_ascii_lowercase(), "a");
                assert_eq!((*x, *y), (180.0, 240.0));
                assert_eq!(b.to_ascii_lowercase(), "b");
            }
            other => panic!("unexpected timeline after PostMessage(WM_PAINT): {other:?}"),
        }
        win32_hook::clear_preserved_close_messages();

        // InvalidateRect control: synthesized WM_PAINT stays untouched after input drains.
        const SW_SHOWNOACTIVATE: i32 = 4;
        unsafe {
            let _ = ShowWindow(main_hwnd, SW_SHOWNOACTIVATE);
            assert_ne!(InvalidateRect(main_hwnd, std::ptr::null(), 0), 0);
            assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'A' as usize, 0), 0);
            assert_ne!(PostMessageW(main_hwnd, WM_LBUTTONDOWN, 1, click_lparam), 0);
            assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'B' as usize, 0), 0);
        }
        assert!(win32_hook::drain_pending_main_window_input_messages());
        assert_eq!(win32_hook::take_close_timeline().len(), 3);
        assert_ne!(
            unsafe { GetUpdateRect(main_hwnd, std::ptr::null_mut(), 0) },
            0,
            "InvalidateRect update region must remain intact when input drains"
        );

        // --- Item 5: Normal draw frame between WM_KEYDOWN and WM_CHAR never eats WM_CHAR (3/3) ---
        let taskbar_button_created = unsafe {
            let name: Vec<u16> = "TaskbarButtonCreated\0".encode_utf16().collect();
            RegisterWindowMessageW(name.as_ptr())
        };
        assert_ne!(taskbar_button_created, 0, "register TaskbarButtonCreated");
        for run in 0..3 {
            // 1. WM_KEYDOWN('A') pumped by external loop -> TranslateMessage queues WM_CHAR('a').
            // `main_hwnd` is a visible top-level window by now, so the shell posts its registered
            // `TaskbarButtonCreated` message to it asynchronously (from explorer.exe, whenever the
            // taskbar button happens to get created). Odd runs post that same message themselves,
            // right behind WM_KEYDOWN('A'), so an unrelated posted message sitting between a
            // keydown and its delayed WM_CHAR is covered on every execution, not only when the
            // shell's timing produces it.
            let post_unrelated = run % 2 == 1;
            unsafe {
                assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'A' as usize, 0), 0);
                if post_unrelated {
                    assert_ne!(PostMessageW(main_hwnd, taskbar_button_created, 0, 0), 0);
                }
                assert_ne!(
                    PeekMessageW(&mut raw, main_hwnd, WM_KEYDOWN, WM_KEYDOWN, PM_REMOVE),
                    0
                );
                let _ = TranslateMessage(&raw);
            }
            // Normal draw frame runs BEFORE WM_CHAR('a') is pumped (carries unconfirmed 'a' over).
            let (_segs_1, _dropped_1) =
                win32_hook::take_frame_segments_with_fallbacks(false, true, false);
            // Now the external loop pumps WM_CHAR('a'), which must NOT be swallowed! Pump the
            // way a real message loop does (strict FIFO, dispatching whatever else is queued)
            // until WM_CHAR('a') itself has been dequeued: it is NOT guaranteed to be the queue
            // head, and a single unfiltered peek that dequeues an unrelated message instead would
            // leave WM_CHAR('a') queued for the minimized-close drain below.
            let mut unrelated_before_char = 0usize;
            let mut pumped_char_a = false;
            for _ in 0..64 {
                unsafe {
                    assert_ne!(
                        PeekMessageW(&mut raw, main_hwnd, 0, 0, PM_REMOVE),
                        0,
                        "run={run}: WM_CHAR('a') must still be queued"
                    );
                    if raw.message == WM_CHAR {
                        pumped_char_a = true;
                        break;
                    }
                    unrelated_before_char += 1;
                    let _ = DispatchMessageW(&raw);
                }
            }
            assert!(
                pumped_char_a && raw.hwnd == main_hwnd && raw.wparam == b'a' as usize,
                "run={run}: external loop must pump WM_CHAR('a')"
            );
            assert!(
                !post_unrelated || unrelated_before_char >= 1,
                "run={run}: posted TaskbarButtonCreated must be pumped ahead of WM_CHAR('a')"
            );
            // Click Note + WM_KEYDOWN('B') -> normal draw frame BEFORE WM_CHAR('b').
            unsafe {
                assert_ne!(PostMessageW(main_hwnd, WM_LBUTTONDOWN, 1, click_lparam), 0);
                assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'B' as usize, 0), 0);
                assert_ne!(
                    PeekMessageW(
                        &mut raw,
                        main_hwnd,
                        WM_LBUTTONDOWN,
                        WM_LBUTTONDOWN,
                        PM_REMOVE
                    ),
                    0
                );
                assert_ne!(
                    PeekMessageW(&mut raw, main_hwnd, WM_KEYDOWN, WM_KEYDOWN, PM_REMOVE),
                    0
                );
                let _ = TranslateMessage(&raw);
            }
            let (segs_mid, _dropped_mid) =
                win32_hook::take_frame_segments_with_fallbacks(true, true, true);
            assert!(segs_mid.saw_click, "run={run}: click must be observed");
            assert_eq!(
                segs_mid.pre_click.len(),
                1,
                "run={run}: real WM_CHAR('a') after intervening paint must NOT be swallowed"
            );
            // Now WM_CHAR('b') is drained on minimized close and must NOT be swallowed either!
            assert!(win32_hook::drain_pending_main_window_input_messages());
            let close_items = win32_hook::take_close_timeline();
            assert_eq!(
                close_items.len(),
                1,
                "run={run}: real WM_CHAR('b') after intervening paint must NOT be swallowed (got {close_items:?})"
            );
            match &close_items[0] {
                super::CloseInputItem::Edit(TextEditEvent::Text(ch)) => {
                    assert_eq!(ch.to_ascii_lowercase(), "b");
                }
                other => panic!("run={run}: expected Text('b'), got {other:?}"),
            }
        }

        // --- Item 6a: Queued SC_RESTORE preserved both after WM_CLOSE and ahead of input ---
        for sc_restore_before_input in [false, true] {
            unsafe {
                let _ = ShowWindow(main_hwnd, SW_SHOWMINNOACTIVE);
                while PeekMessageW(&mut raw, main_hwnd, 0, 0, PM_REMOVE) != 0 {
                    let _ = DispatchMessageW(&raw);
                }
                assert_ne!(
                    IsIconic(main_hwnd),
                    0,
                    "main_hwnd must be minimized before close"
                );
                if sc_restore_before_input {
                    assert_ne!(PostMessageW(main_hwnd, WM_SYSCOMMAND, SC_RESTORE, 0), 0);
                    assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'A' as usize, 0), 0);
                    assert_ne!(PostMessageW(main_hwnd, WM_KEYUP, b'A' as usize, 0), 0);
                } else {
                    assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'A' as usize, 0), 0);
                    assert_ne!(PostMessageW(main_hwnd, WM_SYSCOMMAND, SC_RESTORE, 0), 0);
                }
            }
            assert!(win32_hook::drain_pending_main_window_input_messages());
            let items = win32_hook::take_close_timeline();
            assert_eq!(items.len(), 1);
            // Simulate lock-rejected close: replay preserved main-window messages and pump queue.
            win32_hook::restore_preserved_close_messages();
            unsafe {
                for _ in 0..64 {
                    if PeekMessageW(&mut raw, main_hwnd, 0, 0, PM_REMOVE) == 0 {
                        break;
                    }
                    let _ = DispatchMessageW(&raw);
                }
            }
            assert_eq!(
                unsafe { IsIconic(main_hwnd) },
                0,
                "sc_restore_before_input={sc_restore_before_input}: queued SC_RESTORE must restore minimized main_hwnd"
            );
        }

        // --- Item 6b: main_hwnd SetTimer + WS_CHILD SetTimer & WM_CLOSE all delivered intact ---
        main_counters.timer_hits.store(0, Ordering::SeqCst);
        child_counters.timer_hits.store(0, Ordering::SeqCst);
        child_counters.close_hits.store(0, Ordering::SeqCst);
        child_counters.destroy_hits.store(0, Ordering::SeqCst);
        unsafe {
            assert_ne!(SetTimer(main_hwnd, 1, 10, std::ptr::null()), 0);
            assert_ne!(SetTimer(child_hwnd, 1, 10, std::ptr::null()), 0);
        }
        std::thread::sleep(Duration::from_millis(35));
        unsafe {
            // Post child WM_CLOSE AHEAD of main_hwnd's [A, Click, B] so PeekMessageW(main_hwnd)
            // encounters child_hwnd's message before reaching main_hwnd's input!
            assert_ne!(PostMessageW(child_hwnd, WM_CLOSE, 0, 0), 0);
            assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'A' as usize, 0), 0);
            assert_ne!(PostMessageW(main_hwnd, WM_LBUTTONDOWN, 1, click_lparam), 0);
            assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'B' as usize, 0), 0);
        }
        assert!(win32_hook::drain_pending_main_window_input_messages());
        let main_items = win32_hook::take_close_timeline();
        assert_eq!(
            main_items.len(),
            3,
            "main_hwnd drain must capture [A, Click, B] without child pollution"
        );
        win32_hook::restore_preserved_close_messages();

        // Verify child_hwnd SetTimer, main_hwnd SetTimer, AND child_hwnd WM_CLOSE all arrive!
        // Note: Peek `child_hwnd` first (and KillTimer on it) because Win32 `PeekMessageW(main_hwnd)`
        // also matches `WS_CHILD` descendants of `main_hwnd`!
        unsafe {
            assert_ne!(
                PeekMessageW(&mut raw, child_hwnd, WM_TIMER, WM_TIMER, PM_REMOVE),
                0,
                "WS_CHILD SetTimer WM_TIMER must remain untouched after drain"
            );
            assert_eq!(raw.hwnd, child_hwnd);
            let _ = DispatchMessageW(&raw);
            let _ = KillTimer(child_hwnd, 1);

            assert_ne!(
                PeekMessageW(&mut raw, main_hwnd, WM_TIMER, WM_TIMER, PM_REMOVE),
                0,
                "main_hwnd SetTimer WM_TIMER must remain untouched after drain"
            );
            assert_eq!(raw.hwnd, main_hwnd);
            let _ = DispatchMessageW(&raw);
            let _ = KillTimer(main_hwnd, 1);

            for _ in 0..32 {
                if PeekMessageW(&mut raw, child_hwnd, 0, 0, PM_REMOVE) == 0 {
                    break;
                }
                let _ = DispatchMessageW(&raw);
            }
        }
        assert!(
            main_counters.timer_hits.load(Ordering::SeqCst) >= 1,
            "main_hwnd must receive its SetTimer callback"
        );
        assert!(
            child_counters.timer_hits.load(Ordering::SeqCst) >= 1,
            "WS_CHILD must receive its SetTimer callback"
        );
        assert_eq!(
            child_counters.close_hits.load(Ordering::SeqCst),
            1,
            "WS_CHILD must receive its posted WM_CLOSE"
        );
        assert_eq!(
            child_counters.destroy_hits.load(Ordering::SeqCst),
            1,
            "WS_CHILD must be destroyed on WM_CLOSE"
        );
        assert_eq!(unsafe { IsWindow(child_hwnd) }, 0);

        drop(cleanup);
    }

    /// Round-11 Items 2, 3 & 4 (P2):
    /// - Item 2: Intervening paint frame between `WM_KEYDOWN('A')` and its delayed `WM_CHAR('a')`
    ///   (queued behind `Click(Note)` + `WM_KEYDOWN('B')`) carries over `'a'` in its original
    ///   pre-click slot so `take_close_timeline()` (and visible click frames) produce `[a, Click, b]`
    ///   instead of `[Click, b, a]`, and non-char keydowns expire cleanly after 2 idle frames.
    /// - Item 3: Lock-rejected close replay preserves strict FIFO order across leading `SC_RESTORE`
    ///   and trailing `SC_MINIMIZE` (`[SC_RESTORE, SC_MINIMIZE]`), ending minimized (`IsIconic != 0`).
    /// - Item 4: `WS_CHILD` `WM_TIMER` ahead of main-window input is replayed strictly ahead of a
    ///   trailing `WS_CHILD` `WM_CLOSE` via the FIFO sentinel so a normal message loop delivers
    ///   `1` timer followed by `1` close and destroys the child window.
    #[cfg(windows)]
    #[test]
    #[allow(unsafe_code)]
    fn win32_round11_intervening_paint_carryover_and_fifo_sentinel_main_and_child() {
        use std::ffi::c_void;
        use std::sync::Mutex;
        use std::time::Duration;

        use super::win32_hook;

        type Hwnd = *mut c_void;
        type Hinstance = *mut c_void;
        type Hicon = *mut c_void;
        type Hcursor = *mut c_void;
        type Hbrush = *mut c_void;
        type Hmenu = *mut c_void;
        type WndProc = unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize;

        const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
        const WS_CHILD: u32 = 0x4000_0000;
        const SW_SHOWMINNOACTIVE: i32 = 7;
        const GWLP_USERDATA: i32 = -21;
        const PM_NOREMOVE: u32 = 0x0000;
        const PM_REMOVE: u32 = 0x0001;
        const WM_DESTROY: u32 = 0x0002;
        const WM_CLOSE: u32 = 0x0010;
        const WM_KEYDOWN: u32 = 0x0100;
        const WM_SYSCOMMAND: u32 = 0x0112;
        const WM_TIMER: u32 = 0x0113;
        const WM_LBUTTONDOWN: u32 = 0x0201;
        const WM_LBUTTONUP: u32 = 0x0202;
        const SC_MINIMIZE: usize = 0xF020;
        const SC_RESTORE: usize = 0xF120;

        #[repr(C)]
        struct WndClassExW {
            cb_size: u32,
            style: u32,
            lpfn_wnd_proc: WndProc,
            cb_cls_extra: i32,
            cb_wnd_extra: i32,
            h_instance: Hinstance,
            h_icon: Hicon,
            h_cursor: Hcursor,
            hbr_background: Hbrush,
            lpsz_menu_name: *const u16,
            lpsz_class_name: *const u16,
            h_icon_sm: Hicon,
        }

        #[repr(C)]
        struct RawPoint {
            x: i32,
            y: i32,
        }

        #[repr(C)]
        struct RawMsg {
            hwnd: Hwnd,
            message: u32,
            wparam: usize,
            lparam: isize,
            time: u32,
            pt: RawPoint,
        }

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetModuleHandleW(lp_module_name: *const u16) -> Hinstance;
        }

        #[link(name = "user32")]
        unsafe extern "system" {
            fn RegisterClassExW(lpwcx: *const WndClassExW) -> u16;
            fn CreateWindowExW(
                dw_ex_style: u32,
                lp_class_name: *const u16,
                lp_window_name: *const u16,
                dw_style: u32,
                x: i32,
                y: i32,
                n_width: i32,
                n_height: i32,
                hwnd_parent: Hwnd,
                h_menu: Hmenu,
                h_instance: Hinstance,
                lp_param: *mut c_void,
            ) -> Hwnd;
            fn DestroyWindow(hwnd: Hwnd) -> i32;
            fn DefWindowProcW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize;
            fn PostMessageW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> i32;
            fn PeekMessageW(
                lp_msg: *mut RawMsg,
                hwnd: Hwnd,
                min: u32,
                max: u32,
                remove: u32,
            ) -> i32;
            fn TranslateMessage(lp_msg: *const RawMsg) -> i32;
            fn DispatchMessageW(lp_msg: *const RawMsg) -> isize;
            fn ShowWindow(hwnd: Hwnd, cmd_show: i32) -> i32;
            fn IsIconic(hwnd: Hwnd) -> i32;
            fn SetTimer(hwnd: Hwnd, id: usize, elapse_ms: u32, func: *const c_void) -> usize;
            fn KillTimer(hwnd: Hwnd, id: usize) -> i32;
            fn GetWindowLongPtrW(hwnd: Hwnd, index: i32) -> isize;
            fn SetWindowLongPtrW(hwnd: Hwnd, index: i32, new_long: isize) -> isize;
            fn IsWindow(hwnd: Hwnd) -> i32;
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum RecordedEvent {
            SysCommand(usize),
            Timer,
            Close,
            Destroy,
        }

        struct EventLog {
            events: Mutex<Vec<RecordedEvent>>,
        }

        unsafe extern "system" fn log_wnd_proc(
            hwnd: Hwnd,
            msg: u32,
            wparam: usize,
            lparam: isize,
        ) -> isize {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const EventLog;
            if !ptr.is_null() {
                let log = unsafe { &*ptr };
                match msg {
                    WM_SYSCOMMAND => {
                        let cmd = wparam & 0xFFF0;
                        if cmd == SC_RESTORE || cmd == SC_MINIMIZE {
                            log.events
                                .lock()
                                .unwrap()
                                .push(RecordedEvent::SysCommand(cmd));
                        }
                    }
                    WM_TIMER => {
                        let _ = unsafe { KillTimer(hwnd, wparam) };
                        log.events.lock().unwrap().push(RecordedEvent::Timer);
                        return 0;
                    }
                    WM_CLOSE => {
                        log.events.lock().unwrap().push(RecordedEvent::Close);
                    }
                    WM_DESTROY => {
                        log.events.lock().unwrap().push(RecordedEvent::Destroy);
                        return 0;
                    }
                    _ => {}
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        struct Cleanup {
            hwnds: Vec<Hwnd>,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                win32_hook::clear_preserved_close_messages();
                win32_hook::clear_absorbed_external_close_text();
                win32_hook::set_main_hwnd_for_test(std::ptr::null_mut());
                for &h in &self.hwnds {
                    unsafe {
                        if !h.is_null() && IsWindow(h) != 0 {
                            let _ = KillTimer(h, 1);
                            let _ = SetWindowLongPtrW(h, GWLP_USERDATA, 0);
                            let _ = DestroyWindow(h);
                        }
                    }
                }
            }
        }

        let _hook = win32_hook::HookGuard::install().expect("install win32 hook");
        let hinst = unsafe { GetModuleHandleW(std::ptr::null()) };
        let class_name: Vec<u16> = format!("FoveaR11TestWnd_{}\0", Uuid::new_v4().simple())
            .encode_utf16()
            .collect();
        let wc = WndClassExW {
            cb_size: std::mem::size_of::<WndClassExW>() as u32,
            style: 0,
            lpfn_wnd_proc: log_wnd_proc,
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance: hinst,
            h_icon: std::ptr::null_mut(),
            h_cursor: std::ptr::null_mut(),
            hbr_background: std::ptr::null_mut(),
            lpsz_menu_name: std::ptr::null(),
            lpsz_class_name: class_name.as_ptr(),
            h_icon_sm: std::ptr::null_mut(),
        };
        assert_ne!(unsafe { RegisterClassExW(&wc) }, 0, "register test class");

        let main_title: Vec<u16> = "MainR11\0".encode_utf16().collect();
        let main_hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                main_title.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                200,
                200,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinst,
                std::ptr::null_mut(),
            )
        };
        assert!(!main_hwnd.is_null());
        let mut cleanup = Cleanup {
            hwnds: vec![main_hwnd],
        };

        let main_log = Box::new(EventLog {
            events: Mutex::new(Vec::new()),
        });
        unsafe {
            SetWindowLongPtrW(
                main_hwnd,
                GWLP_USERDATA,
                (&*main_log as *const EventLog) as isize,
            );
        }
        win32_hook::set_main_hwnd_for_test(main_hwnd);
        let click_lparam: isize = ((240isize & 0xFFFF) << 16) | (180isize & 0xFFFF);
        let mut raw = RawMsg {
            hwnd: std::ptr::null_mut(),
            message: 0,
            wparam: 0,
            lparam: 0,
            time: 0,
            pt: RawPoint { x: 0, y: 0 },
        };
        unsafe {
            while PeekMessageW(&mut raw, main_hwnd, 0, 0, PM_REMOVE) != 0 {
                let _ = DispatchMessageW(&raw);
            }
        }
        let _ = win32_hook::take_close_timeline();

        // --- Item 2A: WM_KEYDOWN('A') -> intervening paint -> Click(Note) -> WM_KEYDOWN('B') ->
        // delayed WM_CHAR('a') & WM_CHAR('b') must produce [Text("a"), LeftClick, Text("b")] (3/3) ---
        for run in 0..3 {
            unsafe {
                while PeekMessageW(&mut raw, main_hwnd, 0, 0, PM_REMOVE) != 0 {
                    let _ = DispatchMessageW(&raw);
                }
                let _ = win32_hook::take_close_timeline();
                assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'A' as usize, 0), 0);
                assert_ne!(PostMessageW(main_hwnd, WM_LBUTTONDOWN, 1, click_lparam), 0);
                assert_ne!(PostMessageW(main_hwnd, WM_LBUTTONUP, 0, click_lparam), 0);
                assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'B' as usize, 0), 0);

                // External loop pumps WM_KEYDOWN('A') + TranslateMessage -> WM_CHAR('a') lands at tail.
                loop {
                    assert_ne!(PeekMessageW(&mut raw, main_hwnd, 0, 0, PM_REMOVE), 0);
                    if raw.message == WM_KEYDOWN {
                        let _ = TranslateMessage(&raw);
                        break;
                    }
                    let _ = DispatchMessageW(&raw);
                }
            }

            // Intervening paint frame runs BEFORE WM_CHAR('a') is dequeued!
            let (paint_segs, paint_detached) =
                win32_hook::take_frame_segments_with_fallbacks(false, true, false);
            assert!(
                !paint_segs.saw_click
                    && paint_segs.pre_click.is_empty()
                    && paint_segs.post_click.is_empty(),
                "run={run}: intervening paint must not emit unconfirmed 'a' prematurely"
            );
            assert!(paint_detached.is_empty());

            // External loop pumps Click(Note) + WM_LBUTTONUP + WM_KEYDOWN('B') + TranslateMessage.
            unsafe {
                for _ in 0..3 {
                    assert_ne!(PeekMessageW(&mut raw, main_hwnd, 0, 0, PM_REMOVE), 0);
                    if raw.message == WM_KEYDOWN {
                        let _ = TranslateMessage(&raw);
                    }
                }
            }

            // Minimized close drains delayed WM_CHAR('a') and WM_CHAR('b')!
            assert!(win32_hook::drain_pending_main_window_input_messages());
            let timeline = win32_hook::take_close_timeline();
            assert_eq!(
                timeline.len(),
                3,
                "run={run}: expected [a, Click, b], got {timeline:?}"
            );
            match (&timeline[0], &timeline[1], &timeline[2]) {
                (
                    super::CloseInputItem::Edit(TextEditEvent::Text(a)),
                    super::CloseInputItem::LeftClick { x, y, .. },
                    super::CloseInputItem::Edit(TextEditEvent::Text(b)),
                ) => {
                    assert_eq!(
                        a.to_ascii_lowercase(),
                        "a",
                        "run={run}: delayed 'a' must stay in its original pre-click slot"
                    );
                    assert_eq!((*x, *y), (180.0, 240.0));
                    assert_eq!(
                        b.to_ascii_lowercase(),
                        "b",
                        "run={run}: 'b' must remain in post-click slot"
                    );
                }
                other => panic!("run={run}: unexpected timeline order {other:?}"),
            }
            win32_hook::clear_preserved_close_messages();
        }

        // --- Item 2 expiry check: non-char WM_KEYDOWN with no WM_CHAR in queue expires after 2 idle frames ---
        unsafe {
            assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'A' as usize, 0), 0);
            assert_ne!(PeekMessageW(&mut raw, main_hwnd, 0, 0, PM_REMOVE), 0);
            // Intentionally do NOT call TranslateMessage (simulating a keydown that produces no WM_CHAR).
        }
        let _ = win32_hook::take_frame_segments_with_fallbacks(false, true, false); // idle frame 1
        let _ = win32_hook::take_frame_segments_with_fallbacks(false, true, false); // idle frame 2 -> expires
        assert!(
            win32_hook::take_close_timeline().is_empty(),
            "unconfirmed keydown without queued WM_CHAR must expire after 2 idle frames"
        );

        // --- Item 3: Lock-rejected close with [SC_RESTORE, A, Click, B, SC_MINIMIZE] preserves FIFO
        // order ([SC_RESTORE, SC_MINIMIZE]) and ends minimized (3/3) ---
        for run in 0..3 {
            main_log.events.lock().unwrap().clear();
            unsafe {
                let _ = ShowWindow(main_hwnd, SW_SHOWMINNOACTIVE);
                while PeekMessageW(&mut raw, main_hwnd, 0, 0, PM_REMOVE) != 0 {
                    let _ = DispatchMessageW(&raw);
                }
                assert_ne!(IsIconic(main_hwnd), 0, "run={run}: must start minimized");
                main_log.events.lock().unwrap().clear();

                assert_ne!(PostMessageW(main_hwnd, WM_SYSCOMMAND, SC_RESTORE, 0), 0);
                assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'A' as usize, 0), 0);
                assert_ne!(PostMessageW(main_hwnd, WM_LBUTTONDOWN, 1, click_lparam), 0);
                assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'B' as usize, 0), 0);
                assert_ne!(PostMessageW(main_hwnd, WM_SYSCOMMAND, SC_MINIMIZE, 0), 0);
            }
            assert!(win32_hook::drain_pending_main_window_input_messages());
            let items = win32_hook::take_close_timeline();
            assert_eq!(items.len(), 3, "run={run}: must drain [A, Click, B]");

            // Rejected close replays preserved SC_RESTORE strictly AHEAD of trailing SC_MINIMIZE!
            win32_hook::restore_preserved_close_messages();
            unsafe {
                for _ in 0..64 {
                    if PeekMessageW(&mut raw, main_hwnd, 0, 0, PM_REMOVE) == 0 {
                        break;
                    }
                    let _ = DispatchMessageW(&raw);
                }
            }
            assert_eq!(
                *main_log.events.lock().unwrap(),
                vec![
                    RecordedEvent::SysCommand(SC_RESTORE),
                    RecordedEvent::SysCommand(SC_MINIMIZE),
                ],
                "run={run}: SC_RESTORE must arrive strictly before SC_MINIMIZE"
            );
            assert_ne!(
                unsafe { IsIconic(main_hwnd) },
                0,
                "run={run}: window must end in minimized state after [SC_RESTORE, SC_MINIMIZE]"
            );
        }

        // --- Item 4: WS_CHILD WM_TIMER ahead of main input + trailing WS_CHILD WM_CLOSE delivers
        // exact (1 timer, 1 close, 1 destroy) under a normal unfiltered message loop (both posted
        // WM_TIMER and SetTimer-ready control) ---
        for run in 0..3 {
            let child_title: Vec<u16> = format!("ChildR11_{run}\0").encode_utf16().collect();
            let child_hwnd = unsafe {
                CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    child_title.as_ptr(),
                    WS_CHILD,
                    0,
                    0,
                    80,
                    80,
                    main_hwnd,
                    std::ptr::null_mut(),
                    hinst,
                    std::ptr::null_mut(),
                )
            };
            assert!(!child_hwnd.is_null());
            cleanup.hwnds.push(child_hwnd);

            let child_log = Box::new(EventLog {
                events: Mutex::new(Vec::new()),
            });
            unsafe {
                SetWindowLongPtrW(
                    child_hwnd,
                    GWLP_USERDATA,
                    (&*child_log as *const EventLog) as isize,
                );
                // Start a real `SetTimer` on `WS_CHILD` and confirm its `WM_TIMER` is queued via
                // `PM_NOREMOVE`, then post main-window input + trailing `WS_CHILD` `WM_CLOSE`!
                assert_ne!(SetTimer(child_hwnd, 1, 10, std::ptr::null()), 0);
                std::thread::sleep(Duration::from_millis(30));
                assert_ne!(
                    PeekMessageW(&mut raw, child_hwnd, WM_TIMER, WM_TIMER, PM_NOREMOVE),
                    0,
                    "run={run}: real SetTimer WM_TIMER must be ready"
                );
                assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'A' as usize, 0), 0);
                assert_ne!(PostMessageW(main_hwnd, WM_LBUTTONDOWN, 1, click_lparam), 0);
                assert_ne!(PostMessageW(main_hwnd, WM_KEYDOWN, b'B' as usize, 0), 0);
                assert_ne!(PostMessageW(child_hwnd, WM_CLOSE, 0, 0), 0);
            }

            assert!(win32_hook::drain_pending_main_window_input_messages());
            let main_items = win32_hook::take_close_timeline();
            assert_eq!(main_items.len(), 3, "run={run}: must drain [A, Click, B]");
            win32_hook::restore_preserved_close_messages();

            // Normal unfiltered message loop (no peeking WM_TIMER out-of-order!).
            unsafe {
                for _ in 0..64 {
                    if PeekMessageW(&mut raw, main_hwnd, 0, 0, PM_REMOVE) == 0 {
                        break;
                    }
                    let _ = DispatchMessageW(&raw);
                }
            }
            assert_eq!(
                *child_log.events.lock().unwrap(),
                vec![
                    RecordedEvent::Timer,
                    RecordedEvent::Close,
                    RecordedEvent::Destroy,
                ],
                "run={run}: WS_CHILD must receive 1 WM_TIMER before 1 WM_CLOSE + WM_DESTROY"
            );
            assert_eq!(unsafe { IsWindow(child_hwnd) }, 0);
        }

        drop(cleanup);
    }
}
