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
        let needs_sync = !self.laid_out
            || (self.shadow_width - w).abs() > 0.25
            || (self.shadow_height - h).abs() > 0.25
            || self.theme != shadow_theme
            || self.last_text != text;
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
    SuppressHeldTail,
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

    fn try_consume(&mut self, input: &Input) -> bool {
        if self.is_empty() {
            return false;
        }
        let input_keys: Vec<Key> = input
            .keys
            .iter()
            .copied()
            .filter(|&k| is_text_edit_key(k))
            .collect();
        let text_ok = self.remaining_text.starts_with(&input.text);
        let keys_ok = self.remaining_keys.starts_with(&input_keys);
        if !text_ok || !keys_ok {
            self.clear();
            return false;
        }
        self.remaining_text.drain(..input.text.len());
        self.remaining_keys.drain(..input_keys.len());
        true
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
    /// Last observed display scale factor (used if minimized close creates a shadow target).
    last_scale: f32,
    /// Last observed UI theme (used if minimized close creates a shadow field).
    last_theme: Theme,
    /// Current pass coordination plan.
    frame_plan: FramePlan,
    /// Ensures `prev_focused` consumes `pre_click` at most once per pass.
    prev_focused_consumed_edit: bool,
    /// Tracks held-back CPUI input already applied during Pass 1 of a split frame.
    pending_suppress: PendingHeldSuppression,
    /// Tracks whether the previous pass carried `Key::Tab` so newly Tab-focused fields select all.
    prev_pass_had_tab: bool,
    current_pass_had_tab: bool,
    /// Test-only one-shot override for simulating Win32 ordering / mixed pre+post segments.
    #[cfg(test)]
    test_frame_override: Option<TestFrameOverride>,
    /// Test-only one-shot unconsumed input buffer for simulating minimized `WM_CLOSE` draining.
    #[cfg(test)]
    test_unconsumed_close_events: Option<Vec<TextEditEvent>>,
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
            last_scale: 1.0,
            last_theme: Theme::light(),
            frame_plan: FramePlan::Normal,
            prev_focused_consumed_edit: false,
            pending_suppress: PendingHeldSuppression::default(),
            prev_pass_had_tab: false,
            current_pass_had_tab: false,
            #[cfg(test)]
            test_frame_override: None,
            #[cfg(test)]
            test_unconsumed_close_events: None,
            #[cfg(windows)]
            _win32_hook: win32_hook::HookGuard::install(),
        }
    }

    /// Returns the field that held focus at the end of the previous completed UI pass.
    pub fn focused_field(&self) -> Option<TextFieldKey> {
        self.prev_focused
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
        self.test_unconsumed_close_events = Some(events);
    }

    /// Drains any unconsumed pre-close edit events captured since the last rendered UI pass
    /// (for use when the window is minimized and CPUI skips `App::ui` before `close_requested`).
    pub fn take_unconsumed_events_for_close(&mut self) -> Vec<TextEditEvent> {
        #[cfg(test)]
        if let Some(events) = self.test_unconsumed_close_events.take() {
            return events;
        }
        #[cfg(windows)]
        {
            win32_hook::drain_pending_key_messages();
            let segs = win32_hook::take_frame_segments();
            segs.pre_click
        }
        #[cfg(not(windows))]
        {
            Vec::new()
        }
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
        let now = Instant::now() + self.shadow_click_break;
        let shadow = self
            .shadows
            .entry(key)
            .or_insert_with(|| ShadowField::new(spec, theme));
        let (w, h) = shadow.desired_dimensions(Rect::new(0.0, 0.0, 0.0, 0.0), &theme);
        let Some(target) = ShadowTarget::ensure(&mut self.shadow_target, w, h, scale) else {
            return false;
        };
        let before = draft.clone();
        shadow.sync_layout_and_text(target, draft, Rect::new(0.0, 0.0, 0.0, 0.0), theme, now);
        let outcome = shadow.apply_events(target, draft, now, events, true);
        shadow.authoritative = true;
        *draft != before || outcome.changed
    }

    /// Must be called once at the start of every [`cpui::App::ui`] build pass.
    pub fn begin_pass(&mut self, ui: &Ui<'_>) {
        self.last_scale = ui.scale_factor();
        self.last_theme = ui.theme();
        let input = ui.input();
        let has_edit = has_text_edit_input(input);

        // Always drain the Win32 hook snapshot on every pass so messages already delivered to
        // CPUI can never leak into a later frame or a subsequent minimized `WM_CLOSE`.
        #[cfg(windows)]
        let native_segments = win32_hook::take_frame_segments();
        #[cfg(not(windows))]
        let native_segments = FrameEditSegments::default();

        self.prev_pass_had_tab = self.current_pass_had_tab;
        self.current_pass_had_tab = input.keys.contains(&Key::Tab);
        self.prev_focused_consumed_edit = false;
        self.current_focused = None;
        self.pass_had_press = input.pressed;
        self.pass_pressed_field = None;

        // If Pass 1 of a split frame already applied events that CPUI's `hold_later()` released
        // onto Pass 2, suppress Pass 2's duplicate tail cleanly.
        if !self.pending_suppress.is_empty() {
            if !input.pressed && has_edit && self.pending_suppress.try_consume(input) {
                self.frame_plan = FramePlan::SuppressHeldTail;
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
        self.pass_had_press = false;
        self.pass_pressed_field = None;
        self.prev_focused = self.current_focused;
        self.frame_plan = FramePlan::Normal;
        self.prev_focused_consumed_edit = false;
    }

    fn shadow_now(&self, ui: &Ui<'_>) -> Instant {
        self.shadow_epoch + ui.elapsed() + self.shadow_click_break
    }

    /// Renders a tracked `TextInput` or `Textarea` through `build`, enforcing:
    /// 1. Exact pre-click vs post-click event splitting when clicks and edits share a frame.
    /// 2. Native CPUI [`ShadowField`] execution for 100% identical grapheme clusters, Unicode BiDi
    ///    navigation, CJK soft-wrapping, pointer hit-testing/drag, and `Cut`/`Copy` clipboard
    ///    output.
    /// 3. Authoritative shadow-caret ownership after any same-frame click+edit split so subsequent
    ///    frames insert at the exact true caret instead of CPUI's polluted private caret.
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
            FramePlan::SuppressHeldTail => {
                let mut scratch = before;
                let response = build(ui, &mut scratch);
                let focused = response.focused();
                if focused {
                    self.current_focused = Some(key);
                }
                TrackedInputOutcome {
                    response,
                    changed: false,
                    submitted: false,
                    blurred: was_focused && !focused,
                    focused,
                }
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
        let response = build(ui, &mut scratch);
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
            //     4. mark shadow authoritative so next frame uses the exact caret!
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
            //     3. mark shadow authoritative because the real widget's private caret saw the
            //        polluted flat `cpui::Input` during the scratch pass!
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
        }

        let is_authoritative =
            was_focused && self.shadows.get(&key).is_some_and(|s| s.authoritative);
        let input_has_edit = has_text_edit_input(ui.input());
        let input_has_pointer_activity =
            ui.input().pressed || ui.input().released || ui.input().down;

        // C1: Authoritative shadow path — used after a same-frame split while this field retains
        // focus and receives edits or pointer events. Idle/scroll/hover passes skip shadow work!
        if is_authoritative && (input_has_edit || input_has_pointer_activity) {
            let mut scratch = before.to_string();
            let response = build(ui, &mut scratch);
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

            if !effective_focused {
                if let Some(shadow) = self.shadows.get_mut(&key) {
                    shadow.pointer_down = false;
                    shadow.authoritative = false;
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

            self.current_focused = Some(key);
            return TrackedInputOutcome {
                response,
                changed: *draft != before || step.changed,
                submitted: step.submitted,
                blurred: false,
                focused: true,
            };
        }

        // C2: Standard native CPUI path (also covers idle/scroll/hover frames for authoritative
        // fields with zero shadow overhead!).
        let response = build(ui, draft);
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

            if response.focused() || self.current_focused.is_none() {
                self.current_focused = Some(key);
            }
        } else if blurred && let Some(shadow) = self.shadows.get_mut(&key) {
            shadow.pointer_down = false;
            shadow.authoritative = false;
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
        if has_edit {
            if pre_empty && !post_empty {
                // Pure post-click: use CPUI's authoritative `Input` payload as post_click.
                return Some((Vec::new(), events_from_cpui_input(input), false));
            }
            if !pre_empty && post_empty {
                // Pure pre-click: use CPUI's authoritative `Input` payload as pre_click.
                return Some((events_from_cpui_input(input), Vec::new(), false));
            }
            if has_prev_focused {
                return Some((events_from_cpui_input(input), Vec::new(), false));
            }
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

    use super::{FrameEditSegments, TextEditEvent};

    type Hhook = *mut c_void;
    type Hinstance = *mut c_void;
    type Hwnd = *mut c_void;
    type Hkl = *mut c_void;
    type Himc = *mut c_void;
    type Handle = *mut c_void;
    type Dword = u32;
    type Bool = i32;
    type HookProc = unsafe extern "system" fn(code: i32, wparam: usize, lparam: isize) -> isize;

    const WH_GETMESSAGE: i32 = 3;
    const PM_REMOVE: usize = 0x0001;
    const PM_REMOVE_U32: u32 = 0x0001;

    const WM_KEYFIRST: u32 = 0x0100;
    const WM_KEYDOWN: u32 = 0x0100;
    const WM_CHAR: u32 = 0x0102;
    const WM_UNICHAR: u32 = 0x0109;
    const WM_KEYLAST: u32 = 0x0109;
    const WM_IME_COMPOSITION: u32 = 0x010F;
    const WM_LBUTTONDOWN: u32 = 0x0201;
    const WM_LBUTTONDBLCLK: u32 = 0x0203;
    const WM_IME_CHAR: u32 = 0x0286;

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

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct Msg {
        hwnd: Hwnd,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: Dword,
        pt: Point,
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
        fn GetKeyState(n_virt_key: i32) -> i16;
        fn GetKeyboardState(lp_key_state: *mut u8) -> Bool;
        fn GetKeyboardLayout(id_thread: Dword) -> Hkl;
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
    }

    /// Reference to a flushed `WM_KEYDOWN` fallback so a delayed `WM_CHAR` from `TranslateMessage`
    /// updates it in place instead of duplicating the character.
    struct FlushedFallback {
        scancode: u8,
        in_post_click: bool,
        index: usize,
    }

    struct ThreadHookState {
        hook: Hhook,
        ref_count: usize,
        segments: FrameEditSegments,
        pending_keydown: Option<PendingKeydown>,
        flushed_fallbacks: VecDeque<FlushedFallback>,
        pending_high_surrogate: Option<u16>,
    }

    impl ThreadHookState {
        const fn new() -> Self {
            Self {
                hook: std::ptr::null_mut(),
                ref_count: 0,
                segments: FrameEditSegments {
                    pre_click: Vec::new(),
                    saw_click: false,
                    post_click: Vec::new(),
                },
                pending_keydown: None,
                flushed_fallbacks: VecDeque::new(),
                pending_high_surrogate: None,
            }
        }

        fn reset_frame(&mut self) {
            self.segments = FrameEditSegments::default();
            self.pending_keydown = None;
            self.flushed_fallbacks.clear();
            self.pending_high_surrogate = None;
        }

        fn push_event(&mut self, event: TextEditEvent) -> (bool, usize) {
            let in_post = self.segments.saw_click;
            let vec = if in_post {
                &mut self.segments.post_click
            } else {
                &mut self.segments.pre_click
            };
            let idx = vec.len();
            vec.push(event);
            (in_post, idx)
        }

        fn flush_pending_keydown(&mut self) {
            if let Some(pending) = self.pending_keydown.take()
                && !pending.fallback_text.is_empty()
            {
                let (in_post_click, index) =
                    self.push_event(TextEditEvent::Text(pending.fallback_text));
                self.flushed_fallbacks.push_back(FlushedFallback {
                    scancode: pending.scancode,
                    in_post_click,
                    index,
                });
            }
        }

        fn record_char(&mut self, scancode: u8, text: String) {
            // Check older flushed keydown fallbacks first (FIFO) so a batch of
            // `PostMessage(WM_KEYDOWN)` followed by delayed `TranslateMessage` `WM_CHAR`s updates
            // each earlier slot in order without disturbing a newer `pending_keydown`.
            if let Some(front) = self.flushed_fallbacks.front()
                && front.scancode == scancode
                && let Some(flushed) = self.flushed_fallbacks.pop_front()
            {
                let vec = if flushed.in_post_click {
                    &mut self.segments.post_click
                } else {
                    &mut self.segments.pre_click
                };
                if let Some(TextEditEvent::Text(slot)) = vec.get_mut(flushed.index) {
                    *slot = text;
                }
                return;
            }
            if self.pending_keydown.take().is_some() {
                self.push_event(TextEditEvent::Text(text));
                return;
            }
            self.push_event(TextEditEvent::Text(text));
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

    /// Consumes and resets the current frame's observed Win32 message segments.
    pub(super) fn take_frame_segments() -> FrameEditSegments {
        STATE.with(|cell| {
            let Ok(mut state) = cell.try_borrow_mut() else {
                return FrameEditSegments::default();
            };
            state.flush_pending_keydown();
            let segments = std::mem::take(&mut state.segments);
            state.flushed_fallbacks.clear();
            state.pending_high_surrogate = None;
            segments
        })
    }

    /// Non-blockingly drains any queued keyboard or IME commit messages still sitting in the
    /// current thread's Win32 message queue (e.g. hardware `SendInput` keys queued behind
    /// higher-priority `PostMessage(SC_MINIMIZE)` + `PostMessage(WM_CLOSE)`). Each dequeued
    /// message passes through [`get_message_hook_proc`] automatically.
    pub(super) fn drain_pending_key_messages() {
        let mut msg = Msg {
            hwnd: std::ptr::null_mut(),
            message: 0,
            wparam: 0,
            lparam: 0,
            time: 0,
            pt: Point { x: 0, y: 0 },
        };
        for _ in 0..256 {
            // SAFETY: `PeekMessageW` with `PM_REMOVE` only inspects the current thread's queue
            // within the keyboard message range `WM_KEYFIRST..=WM_KEYLAST`.
            let got_key = unsafe {
                PeekMessageW(
                    &mut msg,
                    std::ptr::null_mut(),
                    WM_KEYFIRST,
                    WM_KEYLAST,
                    PM_REMOVE_U32,
                )
            };
            if got_key != 0 {
                if msg.message == WM_KEYDOWN {
                    // SAFETY: Standard Win32 `TranslateMessage` on a message returned by `PeekMessageW`.
                    unsafe {
                        let _ = TranslateMessage(&msg);
                    }
                }
                continue;
            }
            let got_ime = unsafe {
                PeekMessageW(
                    &mut msg,
                    std::ptr::null_mut(),
                    WM_IME_COMPOSITION,
                    WM_IME_COMPOSITION,
                    PM_REMOVE_U32,
                )
            };
            if got_ime != 0 {
                continue;
            }
            let got_ime_char = unsafe {
                PeekMessageW(
                    &mut msg,
                    std::ptr::null_mut(),
                    WM_IME_CHAR,
                    WM_IME_CHAR,
                    PM_REMOVE_U32,
                )
            };
            if got_ime_char != 0 {
                continue;
            }
            break;
        }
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
        LeftPress,
        Event(TextEditEvent),
        CharCodeUnit { scancode: u8, unit: u16 },
        UniChar(char),
        PrintableKeydown { scancode: u8, fallback: String },
    }

    fn decode_message(msg: &Msg) -> DecodedHookAction {
        match msg.message {
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => DecodedHookAction::LeftPress,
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
                let scancode = ((msg.lparam >> 16) & 0xFF) as u8;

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
            // Decode all Win32 queries BEFORE borrowing thread-local `STATE` for re-entrancy safety.
            let action = decode_message(msg);
            match action {
                DecodedHookAction::None => {}
                DecodedHookAction::LeftPress => {
                    STATE.with(|cell| {
                        if let Ok(mut state) = cell.try_borrow_mut() {
                            state.flush_pending_keydown();
                            state.pending_high_surrogate = None;
                            state.segments.saw_click = true;
                        }
                    });
                }
                DecodedHookAction::Event(ev) => {
                    STATE.with(|cell| {
                        if let Ok(mut state) = cell.try_borrow_mut() {
                            state.flush_pending_keydown();
                            state.pending_high_surrogate = None;
                            state.push_event(ev);
                        }
                    });
                }
                DecodedHookAction::PrintableKeydown { scancode, fallback } => {
                    STATE.with(|cell| {
                        if let Ok(mut state) = cell.try_borrow_mut() {
                            state.flush_pending_keydown();
                            state.pending_high_surrogate = None;
                            state.pending_keydown = Some(PendingKeydown {
                                scancode,
                                fallback_text: fallback,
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
                            state.pending_keydown = None;
                            state.pending_high_surrogate = None;
                            state.push_event(TextEditEvent::Text(ch.to_string()));
                        }
                    });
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
        win32_hook::drain_pending_key_messages();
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
        win32_hook::drain_pending_key_messages();
        let emoji = win32_hook::take_frame_segments();
        assert_eq!(emoji.pre_click, vec![TextEditEvent::Text("😀".to_string())]);
    }
}
