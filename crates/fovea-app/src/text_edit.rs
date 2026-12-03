//! Unified focus, cursor/selection mirroring, pointer hit-testing/drag sync, Win32 same-frame
//! event ordering, same-frame blur replay, and cross-input click isolation for every editable
//! text input in Fovea.
//!
//! CPUI 0.1.3 processes widgets strictly in declaration order within a build pass and aggregates
//! pointer/text events into a flat [`cpui::Input`] struct:
//! 1. When a pass carries queued text/editing keys typed *before* a pointer press outside the
//!    previously focused input `A`, any earlier focusable widget steals `ctx.focus` before `A`
//!    runs, and any newly clicked input `B` would wrongly absorb `A`'s pending text.
//! 2. Conversely, when a pass carries a pointer press on a target input `B` strictly *before*
//!    typing the first character `x`, an earlier focused input `A` still holds `ctx.focus` when
//!    `A` runs and would wrongly absorb `x` meant for `B`.
//!
//! [`TextEditTracker`] handles both directions across all 15 text inputs in Fovea by:
//! - Mirroring each input's `(anchor, caret)` selection and `(scroll_x, scroll_y)` viewport using
//!   CPUI 0.1.3's exact control padding, font metrics, `FontSystem::index_at`/`caret_x`, pointer
//!   click/double-click/triple-click/drag selection, and UAX #29 grapheme & word boundaries.
//! - Installing a lightweight per-thread Win32 `WH_GETMESSAGE` hook (`#[cfg(windows)]`) to observe
//!   whether text/editing input arrived before or after `WM_LBUTTONDOWN` on the same frame.
//! - Routing pre-click edits exclusively to `A` (with shadow-buffer isolation for `B` and exact
//!   blur replay for `A`) and routing post-click edits exclusively to `B` (with shadow-buffer
//!   isolation and immediate blur for `A` when the click landed outside `A`).

use std::collections::HashMap;
use std::ops::Range;
use std::time::Duration;

use cpui::{Font, FontSystem, Input, Key, Rect, Response, TextDirection, Ui};
use uuid::Uuid;

/// Longest gap within a multi-click run, matching CPUI 0.1.3 (`src/context/pointer.rs:12`).
const DOUBLE_CLICK_TIME: Duration = Duration::from_millis(500);
/// Largest distance within a multi-click run in logical pixels (`src/context/pointer.rs:14`).
const DOUBLE_CLICK_DISTANCE: f32 = 4.0;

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

/// Static CPUI `TextInput` layout flags matching how each [`TextFieldKey`] is declared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TextFieldSpec {
    small: bool,
    grouped: bool,
    multiline: bool,
}

impl TextFieldKey {
    const fn spec(self) -> TextFieldSpec {
        match self {
            Self::Search => TextFieldSpec {
                small: true,
                grouped: true,
                multiline: false,
            },
            Self::QuickCapture => TextFieldSpec {
                small: false,
                grouped: true,
                multiline: false,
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
                multiline: false,
            },
            Self::InspectorTaskTitle(_) | Self::InspectorProjectTitle(_) => TextFieldSpec {
                small: false,
                grouped: false,
                multiline: false,
            },
            Self::StageProjectNote(_)
            | Self::InspectorTaskNote(_)
            | Self::InspectorProjectNote(_) => TextFieldSpec {
                small: false,
                grouped: false,
                multiline: true,
            },
        }
    }
}

/// Byte-indexed selection range mirroring CPUI's internal `edit::Cursor`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MirroredCursor {
    pub anchor: usize,
    pub caret: usize,
}

impl MirroredCursor {
    pub const fn at(pos: usize) -> Self {
        Self {
            anchor: pos,
            caret: pos,
        }
    }

    pub const fn span(anchor: usize, caret: usize) -> Self {
        Self { anchor, caret }
    }

    pub fn all(text: &str) -> Self {
        Self::span(0, text.len())
    }

    pub fn selection(self) -> Range<usize> {
        self.caret.min(self.anchor)..self.caret.max(self.anchor)
    }

    pub const fn has_selection(self) -> bool {
        self.caret != self.anchor
    }

    pub fn move_to(&mut self, pos: usize, extend: bool) {
        self.caret = pos;
        if !extend {
            self.anchor = pos;
        }
    }

    pub fn clamp(self, text: &str) -> Self {
        let fit = |mut pos: usize| {
            pos = pos.min(text.len());
            while !text.is_char_boundary(pos) {
                pos -= 1;
            }
            pos
        };
        Self {
            anchor: fit(self.anchor),
            caret: fit(self.caret),
        }
    }
}

/// Per-field mirrored caret and scroll viewport (matching CPUI's `ctx.carets`).
#[derive(Debug, Clone, Copy, Default)]
struct FieldMirrorState {
    cursor: MirroredCursor,
    scroll: (f32, f32),
}

/// Result returned by [`TextEditTracker::show`].
pub struct TrackedInputOutcome {
    pub response: Response,
    /// True if the field's real draft string changed on this pass (via CPUI or blur replay).
    pub changed: bool,
    /// True if Enter submitted this single-line input (via CPUI or blur replay).
    pub submitted: bool,
    /// True if this field held focus on the previous pass and no longer holds focus on this pass.
    pub blurred: bool,
    /// True if this field holds focus on this pass (`response.focused()` or clicked this pass).
    pub focused: bool,
}

/// Outcome of applying queued text and editing keys to a draft buffer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ReplayOutcome {
    changed: bool,
    submitted: bool,
}

/// Relative arrival order of pointer press vs text/editing keys observed within one frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FramePressInputOrder {
    /// Default ordering (or edits observed strictly before `WM_LBUTTONDOWN`): queued edits belong
    /// to the previously focused input; any other clicked input is isolated with a shadow buffer.
    #[default]
    EditsBeforePress,
    /// Pointer left-button press (`WM_LBUTTONDOWN`) arrived strictly *before* all text/editing
    /// input in this frame: if the click landed outside the previously focused input, that old
    /// input is isolated and blurred while the newly clicked input directly receives the edits.
    PressBeforeEdits,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum FramePressMode {
    #[default]
    None,
    EditsBeforePress,
    PressBeforeEdits,
}

/// Computed CPUI `TextInput` layout metrics for one widget pass.
#[derive(Debug, Clone, Copy)]
struct InputGeometry {
    font: Font,
    line: f32,
    advance: f32,
    inset: f32,
    pad_y: f32,
    view: (f32, f32),
    wrap_width: Option<f32>,
}

/// Application-wide focus, cursor/scroll mirror, Win32 event ordering, and cross-input isolation
/// state across build passes.
pub struct TextEditTracker {
    /// Field that held focus at the end of the previous build pass.
    prev_focused: Option<TextFieldKey>,
    /// Mirrored selection and scroll offset kept per field across passes.
    field_states: HashMap<TextFieldKey, FieldMirrorState>,
    /// Field reporting focus during the current build pass.
    current_focused: Option<TextFieldKey>,
    /// Same-frame pointer-press vs text-edit coordination mode for the current pass.
    frame_press_mode: FramePressMode,
    /// Ensures `prev_focused` applies queued text/editing keys at most once per pass.
    prev_focused_consumed_edit: bool,
    /// Consecutive click count (1 = single, 2 = double, 3+ = triple) matching `cpui::Context`.
    clicks: u32,
    /// Timestamp and logical pointer coordinates of the last press.
    last_press: Option<(Duration, (f32, f32))>,
    /// Tracks whether the previous pass carried `Key::Tab` so newly Tab-focused fields mirror
    /// CPUI's `Cursor::all` selection.
    prev_pass_had_tab: bool,
    current_pass_had_tab: bool,
    /// Test-only one-shot override for simulating Win32 `WH_GETMESSAGE` ordering in offscreen
    /// tests without a native Win32 message queue.
    #[cfg(test)]
    test_press_order_override: Option<FramePressInputOrder>,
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
    /// Creates a new tracker and installs the per-thread Win32 input-order hook on Windows.
    pub fn new() -> Self {
        Self {
            prev_focused: None,
            field_states: HashMap::new(),
            current_focused: None,
            frame_press_mode: FramePressMode::None,
            prev_focused_consumed_edit: false,
            clicks: 0,
            last_press: None,
            prev_pass_had_tab: false,
            current_pass_had_tab: false,
            #[cfg(test)]
            test_press_order_override: None,
            #[cfg(windows)]
            _win32_hook: win32_hook::HookGuard::install(),
        }
    }

    /// Overrides the observed press-vs-edit ordering for the next frame that carries both
    /// `input.pressed` and text/editing input (used by `cpui::Offscreen` tests).
    #[cfg(test)]
    pub fn set_next_press_order_for_test(&mut self, order: FramePressInputOrder) {
        self.test_press_order_override = Some(order);
    }

    /// Must be called once at the start of every [`cpui::App::ui`] build pass.
    pub fn begin_pass(&mut self, ui: &Ui<'_>) {
        let input = ui.input();
        let now = ui.elapsed();

        if input.pressed {
            let at = input.pointer.unwrap_or_default();
            let near = self.last_press.is_some_and(|(t, p)| {
                now.saturating_sub(t) <= DOUBLE_CLICK_TIME
                    && (at.0 - p.0).abs() <= DOUBLE_CLICK_DISTANCE
                    && (at.1 - p.1).abs() <= DOUBLE_CLICK_DISTANCE
            });
            self.clicks = if near { self.clicks + 1 } else { 1 };
            self.last_press = Some((now, at));
        }

        // Always drain the Win32 hook snapshot on every pass so stale messages from an earlier
        // frame never bleed into a later press+edit frame.
        #[cfg(windows)]
        let native_order = win32_hook::take_frame_order();
        #[cfg(not(windows))]
        let native_order: Option<FramePressInputOrder> = None;

        let has_press_and_edit =
            self.prev_focused.is_some() && input.pressed && has_text_edit_input(input);
        self.frame_press_mode = if has_press_and_edit {
            #[cfg(test)]
            let resolved = self
                .test_press_order_override
                .take()
                .or(native_order)
                .unwrap_or(FramePressInputOrder::EditsBeforePress);
            #[cfg(not(test))]
            let resolved = native_order.unwrap_or(FramePressInputOrder::EditsBeforePress);

            match resolved {
                FramePressInputOrder::EditsBeforePress => FramePressMode::EditsBeforePress,
                FramePressInputOrder::PressBeforeEdits => FramePressMode::PressBeforeEdits,
            }
        } else {
            FramePressMode::None
        };

        self.prev_pass_had_tab = self.current_pass_had_tab;
        self.current_pass_had_tab = input.keys.contains(&Key::Tab);
        self.prev_focused_consumed_edit = false;
        self.current_focused = None;
    }

    /// Must be called once at the end of every [`cpui::App::ui`] build pass.
    pub fn end_pass(&mut self) {
        self.prev_focused = self.current_focused;
        self.frame_press_mode = FramePressMode::None;
        self.prev_focused_consumed_edit = false;
    }

    /// Renders a tracked `TextInput` or `Textarea` through `build`, enforcing:
    /// 1. Same-frame event ordering isolation (pre-click edits stay on the old focused field;
    ///    post-click edits flow cleanly to the newly clicked field without leaking back).
    /// 2. Exact `(anchor, caret)` + `(scroll_x, scroll_y)` mirroring across pointer clicks,
    ///    double/triple clicks, drags, Shift+click, keyboard navigation, and UAX #29 boundaries.
    /// 3. Exact same-frame blur replay when an earlier widget stole focus on an edits-before-press
    ///    pass.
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
            spec.multiline, multiline,
            "TextFieldKey::{key:?} multiline flag mismatch"
        );
        let was_focused = self.prev_focused == Some(key);

        // Case 1: Edits arrived BEFORE the mouse press, and this is NOT the previously focused
        // field: isolate with a shadow buffer so the old field's edits never leak into this field.
        if self.frame_press_mode == FramePressMode::EditsBeforePress && !was_focused {
            let mut shadow = draft.clone();
            let response = build(ui, &mut shadow);
            let clicked_this = ui.input().pressed && response.hovered();
            if clicked_this && let Some(ptr) = ui.input().pointer {
                let geom = input_geometry(ui, spec, response.rect());
                let prev =
                    self.field_states
                        .get(&key)
                        .copied()
                        .unwrap_or_else(|| FieldMirrorState {
                            cursor: MirroredCursor::at(draft.len()),
                            scroll: (0.0, 0.0),
                        });
                let lines = layout_lines(ui.font_system(), &geom, draft);
                let pos = hit_test(
                    ui.font_system(),
                    &geom,
                    draft,
                    &lines,
                    to_text_coords(response.rect(), &geom, ptr, prev.scroll),
                );
                let mut cursor = prev.cursor.clamp(draft);
                apply_pointer_click(&mut cursor, draft, pos, self.clicks, ui.input().shift);
                let caret_pt = caret_point(ui.font_system(), &geom, draft, &lines, cursor.caret);
                let scroll = scroll_to(
                    ui.font_system(),
                    &geom,
                    draft,
                    &lines,
                    caret_pt,
                    prev.scroll,
                );
                self.field_states
                    .insert(key, FieldMirrorState { cursor, scroll });
            }
            return TrackedInputOutcome {
                focused: response.focused(),
                response,
                changed: false,
                submitted: false,
                blurred: false,
            };
        }

        // Case 2: Mouse press arrived strictly BEFORE the edits, and this IS the previously
        // focused field: run against a shadow buffer first so if the click landed outside this
        // field, CPUI's declaration-order `Editor::keys()` cannot write the post-click text back
        // into this field.
        if self.frame_press_mode == FramePressMode::PressBeforeEdits && was_focused {
            let before = draft.clone();
            let mut shadow = before.clone();
            let response = build(ui, &mut shadow);
            let clicked_self = response.hovered();
            if !clicked_self {
                return TrackedInputOutcome {
                    response,
                    changed: false,
                    submitted: false,
                    blurred: true,
                    focused: false,
                };
            }
            // The click landed inside the same already-focused field before typing: keep edits.
            *draft = shadow;
            let changed = *draft != before || response.changed();
            let submitted = response.submitted();
            self.update_focused_mirror(ui, key, spec, &before, draft, &response, true, true);
            self.current_focused = Some(key);
            return TrackedInputOutcome {
                response,
                changed,
                submitted,
                blurred: false,
                focused: true,
            };
        }

        // Case 3: Normal path (no cross-input press, or old field on EditsBeforePress, or newly
        // clicked target field on PressBeforeEdits).
        let before = draft.clone();
        let response = build(ui, draft);
        let input_pressed = ui.input().pressed;
        let clicked_this = input_pressed && response.hovered();
        let effective_focused = response.focused() || clicked_this;
        let blurred = was_focused && !effective_focused;
        let mut changed = *draft != before || response.changed();
        let mut submitted = response.submitted();

        if effective_focused {
            self.update_focused_mirror(
                ui,
                key,
                spec,
                &before,
                draft,
                &response,
                was_focused,
                clicked_this,
            );
            if was_focused && has_text_edit_input(ui.input()) {
                self.prev_focused_consumed_edit = true;
            }
            if response.focused() || self.current_focused.is_none() {
                self.current_focused = Some(key);
            }
        } else if blurred
            && self.frame_press_mode == FramePressMode::EditsBeforePress
            && !self.prev_focused_consumed_edit
        {
            let geom = input_geometry(ui, spec, response.rect());
            let prev = self
                .field_states
                .get(&key)
                .copied()
                .unwrap_or(FieldMirrorState {
                    cursor: MirroredCursor::at(draft.len()),
                    scroll: (0.0, 0.0),
                });
            let mut cursor = prev.cursor.clamp(draft);
            let replay = apply_input_to_buffer(
                draft,
                &mut cursor,
                ui.input(),
                spec.multiline,
                Some((ui.font_system(), &geom)),
            );
            let lines = layout_lines(ui.font_system(), &geom, draft);
            let caret_pt = caret_point(ui.font_system(), &geom, draft, &lines, cursor.caret);
            let scroll = scroll_to(
                ui.font_system(),
                &geom,
                draft,
                &lines,
                caret_pt,
                prev.scroll,
            );
            self.field_states
                .insert(key, FieldMirrorState { cursor, scroll });
            self.prev_focused_consumed_edit = true;
            changed |= replay.changed;
            submitted |= replay.submitted;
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
    fn update_focused_mirror(
        &mut self,
        ui: &Ui<'_>,
        key: TextFieldKey,
        spec: TextFieldSpec,
        before: &str,
        after: &str,
        response: &Response,
        was_focused: bool,
        clicked_this: bool,
    ) {
        let input = ui.input();
        let fonts = ui.font_system();
        let rect = response.rect();
        let geom = input_geometry(ui, spec, rect);
        let prev = self
            .field_states
            .get(&key)
            .copied()
            .unwrap_or(FieldMirrorState {
                cursor: MirroredCursor::at(before.len()),
                scroll: (0.0, 0.0),
            });
        let mut cursor = prev.cursor.clamp(before);
        let scroll = prev.scroll;

        let dragged_this = !input.pressed
            && response.pressed()
            && input.down
            && self.last_press.map(|(_, at)| at) != input.pointer;

        // Mirror CPUI's `Editor::pointer()` order: pointer press/drag runs BEFORE `Editor::keys()`.
        if clicked_this && let Some(ptr) = input.pointer {
            let lines = layout_lines(fonts, &geom, before);
            let pos = hit_test(
                fonts,
                &geom,
                before,
                &lines,
                to_text_coords(rect, &geom, ptr, scroll),
            );
            apply_pointer_click(&mut cursor, before, pos, self.clicks, input.shift);
        } else if dragged_this && let Some(ptr) = input.pointer {
            let lines = layout_lines(fonts, &geom, before);
            let pos = hit_test(
                fonts,
                &geom,
                before,
                &lines,
                to_text_coords(rect, &geom, ptr, scroll),
            );
            cursor.move_to(pos, true);
        } else if !was_focused && self.prev_pass_had_tab {
            cursor = MirroredCursor::all(before);
        }

        if has_text_edit_input(input) {
            let mut simulated = before.to_string();
            let mut sim_cursor = cursor;
            let _ = apply_input_to_buffer(
                &mut simulated,
                &mut sim_cursor,
                input,
                spec.multiline,
                Some((fonts, &geom)),
            );
            if simulated == after {
                cursor = sim_cursor;
            } else {
                cursor = infer_cursor_from_diff(before, after);
            }
        } else if after != before {
            cursor = infer_cursor_from_diff(before, after);
        } else {
            cursor = cursor.clamp(after);
        }

        let after_lines = layout_lines(fonts, &geom, after);
        let caret_pt = caret_point(fonts, &geom, after, &after_lines, cursor.caret);
        let next_scroll = scroll_to(fonts, &geom, after, &after_lines, caret_pt, scroll);
        self.field_states.insert(
            key,
            FieldMirrorState {
                cursor,
                scroll: next_scroll,
            },
        );
    }
}

fn apply_pointer_click(
    cursor: &mut MirroredCursor,
    text: &str,
    pos: usize,
    clicks: u32,
    shift: bool,
) {
    match clicks {
        2 => {
            let word = word_at(text, pos);
            *cursor = MirroredCursor::span(word.start, word.end);
        }
        n if n >= 3 => {
            *cursor = MirroredCursor::all(text);
        }
        _ => {
            cursor.move_to(pos, shift);
        }
    }
}

fn input_geometry(ui: &Ui<'_>, spec: TextFieldSpec, rect: Rect) -> InputGeometry {
    let theme = ui.theme();
    let size = if spec.small {
        theme.font_size_sm
    } else {
        theme.font_size
    };
    let font = Font::ui(size);
    let metrics = ui.font_system().metrics(font);
    let line = (metrics.ascent + metrics.descent).ceil();
    let control_padding = if spec.small {
        theme.spacing * 1.25
    } else {
        theme.spacing * 1.75
    };
    let control_height = if spec.small {
        theme.control_height_sm
    } else {
        theme.control_height
    };
    let pad_x = control_padding * 10.0 / 14.0;
    let pad_y = ((control_height - line) / 2.0).max(2.0);
    let inset = if spec.grouped { 0.0 } else { pad_x };
    let view = (rect.w - 2.0 * inset, rect.h - 2.0 * pad_y);
    let advance = if spec.multiline {
        (size * 1.5).max(line).round()
    } else {
        line
    };
    let wrap_width = spec.multiline.then_some(if rect.w > 0.0 {
        view.0.max(1.0)
    } else {
        f32::INFINITY
    });
    InputGeometry {
        font,
        line,
        advance,
        inset,
        pad_y,
        view,
        wrap_width,
    }
}

fn to_text_coords(
    rect: Rect,
    geom: &InputGeometry,
    pointer: (f32, f32),
    scroll: (f32, f32),
) -> (f32, f32) {
    (
        pointer.0 - rect.x - geom.inset + scroll.0,
        pointer.1 - rect.y - geom.pad_y + scroll.1,
    )
}

fn layout_lines(fonts: &FontSystem, geom: &InputGeometry, text: &str) -> Vec<(usize, usize)> {
    let Some(width) = geom.wrap_width else {
        return vec![(0, text.len())];
    };
    if width.is_infinite() {
        let mut lines = Vec::new();
        let mut base = 0;
        for paragraph in text.split('\n') {
            let trimmed_len = paragraph.trim_end_matches(' ').len();
            lines.push((base, base + trimmed_len));
            base += paragraph.len() + 1;
        }
        if lines.is_empty() {
            lines.push((0, 0));
        }
        return lines;
    }

    let mut lines = Vec::new();
    let mut base = 0;
    for paragraph in text.split('\n') {
        let mut start = base;
        let mut used = 0.0f32;
        let mut ink = false;
        let mut iter = wrap_units(paragraph, base).into_iter();
        for unit in &mut iter {
            let visible_end = unit.start + text[unit.clone()].trim_end_matches(' ').len();
            let visible_w = fonts.measure(geom.font, &text[unit.start..visible_end]);
            if ink && used + visible_w > width {
                let end = start + text[start..unit.start].trim_end_matches(' ').len();
                lines.push((start, end));
                start = unit.start;
                used = 0.0;
                ink = false;
            }
            if !ink && visible_w > 0.0 && used + visible_w > width {
                for (rel, g) in grapheme_indices(&text[unit.clone()]) {
                    let at = unit.start + rel;
                    let w = fonts.measure(geom.font, g);
                    let g_vis = !g.trim().is_empty();
                    if ink && g_vis && used + w > width {
                        let end = start + text[start..at].trim_end_matches(' ').len();
                        lines.push((start, end));
                        start = at;
                        used = 0.0;
                    }
                    used += w;
                    ink |= g_vis;
                }
                continue;
            }
            used += fonts.measure(geom.font, &text[unit]);
            ink |= visible_w > 0.0;
        }
        let end = start
            + text[start..base + paragraph.len()]
                .trim_end_matches(' ')
                .len();
        lines.push((start, end));
        base += paragraph.len() + 1;
    }
    if lines.is_empty() {
        lines.push((0, 0));
    }
    lines
}

/// Breaks a single paragraph into word/CJK/space units mirroring `cpui::wrap`.
fn wrap_units(paragraph: &str, base: usize) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut iter = grapheme_indices(paragraph).into_iter().peekable();
    while let Some((start, g)) = iter.next() {
        let mut end = start + g.len();
        let first = g.chars().next();
        if first == Some(' ') {
            while let Some(&(_, ng)) = iter.peek() {
                if ng == " " {
                    end += ng.len();
                    iter.next();
                } else {
                    break;
                }
            }
            out.push(base + start..base + end);
            continue;
        }
        if first.is_some_and(is_cjk_ideograph_or_kana) {
            out.push(base + start..base + end);
            continue;
        }
        while let Some(&(_, ng)) = iter.peek() {
            let c = ng.chars().next();
            if c == Some(' ') || c.is_some_and(is_cjk_ideograph_or_kana) {
                break;
            }
            end += ng.len();
            iter.next();
        }
        // Attach trailing spaces to the preceding unit, matching CPUI's `wrap::units`.
        while let Some(&(_, ng)) = iter.peek() {
            if ng == " " {
                end += ng.len();
                iter.next();
            } else {
                break;
            }
        }
        out.push(base + start..base + end);
    }
    out
}

fn line_of(lines: &[(usize, usize)], pos: usize) -> usize {
    lines
        .partition_point(|&(start, _)| start <= pos)
        .saturating_sub(1)
}

fn hit_test(
    fonts: &FontSystem,
    geom: &InputGeometry,
    text: &str,
    lines: &[(usize, usize)],
    at: (f32, f32),
) -> usize {
    let row = ((at.1 / geom.advance).floor().max(0.0) as usize).min(lines.len().saturating_sub(1));
    let (start, end) = lines[row];
    let line = &text[start..end];
    let dir = TextDirection::of(line);
    let idx = fonts.index_at(geom.font, line, dir, at.0);
    (start + idx).min(text.len())
}

fn caret_point(
    fonts: &FontSystem,
    geom: &InputGeometry,
    text: &str,
    lines: &[(usize, usize)],
    pos: usize,
) -> (f32, f32) {
    let row = line_of(lines, pos);
    let (start, end) = lines[row];
    let line = &text[start..end];
    let dir = TextDirection::of(line);
    let at = pos.clamp(start, end) - start;
    (
        fonts.caret_x(geom.font, line, dir, at),
        row as f32 * geom.advance,
    )
}

fn scroll_to(
    fonts: &FontSystem,
    geom: &InputGeometry,
    text: &str,
    lines: &[(usize, usize)],
    caret: (f32, f32),
    scroll: (f32, f32),
) -> (f32, f32) {
    if geom.view.0 <= 0.0 || geom.view.1 <= 0.0 {
        return scroll;
    }
    let fit = |pos: f32, len: f32, s: f32, extent: f32, view: f32| {
        let s = s.min(pos).max(pos + len - view);
        s.min((extent - view).max(0.0)).max(0.0)
    };
    if geom.wrap_width.is_some() {
        let extent = lines.len() as f32 * geom.advance;
        (0.0, fit(caret.1, geom.line, scroll.1, extent, geom.view.1))
    } else {
        let extent = fonts.measure(geom.font, text) + 2.0;
        (fit(caret.0, 2.0, scroll.0, extent, geom.view.0), 0.0)
    }
}

/// Returns whether `key` is an editing or navigation key handled by CPUI's `TextInput` / `Textarea`.
pub fn is_text_edit_key(key: Key) -> bool {
    matches!(
        key,
        Key::Backspace
            | Key::Delete
            | Key::Cut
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

/// Returns whether `input` carries queued text or any text-editing/navigation key.
pub fn has_text_edit_input(input: &Input) -> bool {
    !input.text.is_empty() || input.keys.iter().copied().any(is_text_edit_key)
}

/// Applies `input.text` and `input.keys` in CPUI's exact `Editor::keys` order onto `text` using
/// `cursor`.
fn apply_input_to_buffer(
    text: &mut String,
    cursor: &mut MirroredCursor,
    input: &Input,
    multiline: bool,
    layout: Option<(&FontSystem, &InputGeometry)>,
) -> ReplayOutcome {
    let mut outcome = ReplayOutcome::default();
    *cursor = cursor.clamp(text);

    if !input.text.is_empty() {
        let flat = flatten_text(&input.text, multiline);
        if !flat.is_empty() {
            replace_selection(text, cursor, &flat);
            outcome.changed = true;
        }
    }

    let shift = input.shift;
    for &key in &input.keys {
        match key {
            Key::Backspace => {
                if backspace(text, cursor) {
                    outcome.changed = true;
                }
            }
            Key::Delete => {
                if delete_forward(text, cursor) {
                    outcome.changed = true;
                }
            }
            Key::Cut => {
                if cursor.has_selection() && delete_selection(text, cursor) {
                    outcome.changed = true;
                }
            }
            Key::Enter => {
                if multiline {
                    replace_selection(text, cursor, "\n");
                    outcome.changed = true;
                } else {
                    outcome.submitted = true;
                }
            }
            Key::Left => {
                if cursor.has_selection() && !shift {
                    let start = cursor.selection().start;
                    cursor.move_to(start, false);
                } else {
                    let pos = prev_grapheme(text, cursor.caret);
                    cursor.move_to(pos, shift);
                }
            }
            Key::Right => {
                if cursor.has_selection() && !shift {
                    let end = cursor.selection().end;
                    cursor.move_to(end, false);
                } else {
                    let pos = next_grapheme(text, cursor.caret);
                    cursor.move_to(pos, shift);
                }
            }
            Key::WordLeft => {
                let pos = prev_word(text, cursor.caret);
                cursor.move_to(pos, shift);
            }
            Key::WordRight => {
                let pos = next_word(text, cursor.caret);
                cursor.move_to(pos, shift);
            }
            Key::Home => {
                let (start, _) = match layout {
                    Some((fonts, geom)) if multiline => {
                        let lines = layout_lines(fonts, geom, text);
                        lines[line_of(&lines, cursor.caret)]
                    }
                    _ => line_bounds(text, cursor.caret, multiline),
                };
                cursor.move_to(start, shift);
            }
            Key::End => {
                let (_, end) = match layout {
                    Some((fonts, geom)) if multiline => {
                        let lines = layout_lines(fonts, geom, text);
                        lines[line_of(&lines, cursor.caret)]
                    }
                    _ => line_bounds(text, cursor.caret, multiline),
                };
                cursor.move_to(end, shift);
            }
            Key::Up => {
                if multiline {
                    let pos = match layout {
                        Some((fonts, geom)) => {
                            move_vertical_visual(fonts, geom, text, cursor.caret, -1.0)
                        }
                        None => move_vertical(text, cursor.caret, -1),
                    };
                    cursor.move_to(pos, shift);
                } else {
                    cursor.move_to(0, shift);
                }
            }
            Key::Down => {
                if multiline {
                    let pos = match layout {
                        Some((fonts, geom)) => {
                            move_vertical_visual(fonts, geom, text, cursor.caret, 1.0)
                        }
                        None => move_vertical(text, cursor.caret, 1),
                    };
                    cursor.move_to(pos, shift);
                } else {
                    cursor.move_to(text.len(), shift);
                }
            }
            Key::SelectAll => {
                *cursor = MirroredCursor::all(text);
            }
            _ => {}
        }
    }

    outcome
}

fn move_vertical_visual(
    fonts: &FontSystem,
    geom: &InputGeometry,
    text: &str,
    pos: usize,
    dy: f32,
) -> usize {
    let lines = layout_lines(fonts, geom, text);
    let (x, y) = caret_point(fonts, geom, text, &lines, pos);
    let target = y + geom.advance * (dy + 0.5);
    if target < 0.0 {
        0
    } else if target >= lines.len() as f32 * geom.advance {
        text.len()
    } else {
        hit_test(fonts, geom, text, &lines, (x, target))
    }
}

fn flatten_text(text: &str, multiline: bool) -> std::borrow::Cow<'_, str> {
    if multiline || !text.contains(['\n', '\r']) {
        std::borrow::Cow::Borrowed(text)
    } else {
        std::borrow::Cow::Owned(text.replace(['\n', '\r'], " "))
    }
}

fn replace_selection(text: &mut String, cursor: &mut MirroredCursor, insert: &str) {
    let range = cursor.selection();
    text.replace_range(range.clone(), insert);
    *cursor = MirroredCursor::at(range.start + insert.len());
}

fn delete_selection(text: &mut String, cursor: &mut MirroredCursor) -> bool {
    let range = cursor.selection();
    *cursor = MirroredCursor::at(range.start);
    if range.is_empty() {
        return false;
    }
    text.replace_range(range, "");
    true
}

fn backspace(text: &mut String, cursor: &mut MirroredCursor) -> bool {
    if !cursor.has_selection() {
        cursor.anchor = prev_grapheme(text, cursor.caret);
    }
    delete_selection(text, cursor)
}

fn delete_forward(text: &mut String, cursor: &mut MirroredCursor) -> bool {
    if !cursor.has_selection() {
        cursor.anchor = next_grapheme(text, cursor.caret);
    }
    delete_selection(text, cursor)
}

// ---------------------------------------------------------------------------
// UAX #29 Extended Grapheme Cluster & Word Boundary Segmentation
// Matching CPUI 0.1.3 (`src/edit.rs` + `unicode-segmentation`).
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GraphemeClass {
    Cr,
    Lf,
    Control,
    Extend,
    Zwj,
    RegionalIndicator,
    Prepend,
    SpacingMark,
    HangulL,
    HangulV,
    HangulT,
    HangulLv,
    HangulLvt,
    ExtendedPictographic,
    Other,
}

fn is_combining_or_extend(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        // Combining Diacritical Marks & Extensions & Symbols & Half Marks
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1..=0x05C2
            | 0x05C4..=0x05C5
            | 0x05C7
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x06D6..=0x06DC
            | 0x06DF..=0x06E4
            | 0x06E7..=0x06E8
            | 0x06EA..=0x06ED
            | 0x0711
            | 0x0730..=0x074A
            | 0x07A6..=0x07B0
            | 0x07EB..=0x07F3
            | 0x07FD
            | 0x0816..=0x0819
            | 0x081B..=0x0823
            | 0x0825..=0x0827
            | 0x0829..=0x082D
            | 0x0859..=0x085B
            | 0x0898..=0x089F
            | 0x08CA..=0x08E1
            | 0x08E3..=0x0902
            | 0x093A
            | 0x093C
            | 0x0941..=0x0948
            | 0x094D
            | 0x0951..=0x0957
            | 0x0962..=0x0963
            | 0x0981
            | 0x09BC
            | 0x09BE
            | 0x09C1..=0x09C4
            | 0x09CD
            | 0x09D7
            | 0x09E2..=0x09E3
            | 0x0E31
            | 0x0E34..=0x0E3A
            | 0x0E47..=0x0E4E
            | 0x0EB1
            | 0x0EB4..=0x0EBC
            | 0x0EC8..=0x0ECE
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200C // ZWNJ
            | 0x20D0..=0x20FF // Combining Diacritical Marks for Symbols (incl. 20E3 keycap)
            | 0x302A..=0x302F // Ideographic Tone Marks
            | 0x3099..=0x309A // Combining Katakana-Hiragana Voiced Sound Marks
            | 0xFE00..=0xFE0F // Variation Selectors
            | 0xFE20..=0xFE2F // Combining Half Marks
            | 0xFF9E..=0xFF9F // Halfwidth Kana Voiced Sound Marks
            | 0x1F3FB..=0x1F3FF // Emoji Fitzpatrick Skin-Tone Modifiers
            | 0xE0020..=0xE007F // Tag Characters (e.g. subdivision flags)
            | 0xE0100..=0xE01EF // Variation Selectors Supplement
    )
}

fn is_spacing_mark(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        0x0903
            | 0x093B
            | 0x093E..=0x0940
            | 0x0949..=0x094C
            | 0x094E..=0x094F
            | 0x0982..=0x0983
            | 0x09BF..=0x09C0
            | 0x09C7..=0x09C8
            | 0x09CB..=0x09CC
            | 0x0E33
            | 0x0EB3
    )
}

fn is_extended_pictographic(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        0x00A9
            | 0x00AE
            | 0x203C
            | 0x2049
            | 0x2122
            | 0x2139
            | 0x2194..=0x2199
            | 0x21A9..=0x21AA
            | 0x231A..=0x231B
            | 0x2328
            | 0x23CF
            | 0x23E9..=0x23F3
            | 0x23F8..=0x23FA
            | 0x24C2
            | 0x25AA..=0x25AB
            | 0x25B6
            | 0x25C0
            | 0x25FB..=0x25FE
            | 0x2600..=0x27BF
            | 0x2934..=0x2935
            | 0x2B05..=0x2B07
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x3030
            | 0x303D
            | 0x3297
            | 0x3299
            | 0x1F000..=0x1FAFF
    )
}

fn is_regional_indicator(c: char) -> bool {
    matches!(c as u32, 0x1F1E6..=0x1F1FF)
}

fn grapheme_class(c: char) -> GraphemeClass {
    let u = c as u32;
    match c {
        '\r' => GraphemeClass::Cr,
        '\n' => GraphemeClass::Lf,
        '\u{200D}' => GraphemeClass::Zwj,
        _ if is_regional_indicator(c) => GraphemeClass::RegionalIndicator,
        _ if is_combining_or_extend(c) => GraphemeClass::Extend,
        _ if is_spacing_mark(c) => GraphemeClass::SpacingMark,
        _ if matches!(u, 0x0600..=0x0605 | 0x06DD | 0x070F | 0x0890..=0x0891 | 0x08E2) => {
            GraphemeClass::Prepend
        }
        _ if matches!(u, 0x1100..=0x115F | 0xA960..=0xA97C) => GraphemeClass::HangulL,
        _ if matches!(u, 0x1160..=0x11A7 | 0xD7B0..=0xD7C6) => GraphemeClass::HangulV,
        _ if matches!(u, 0x11A8..=0x11FF | 0xD7CB..=0xD7FB) => GraphemeClass::HangulT,
        _ if matches!(u, 0xAC00..=0xD7A3) => {
            if (u - 0xAC00).is_multiple_of(28) {
                GraphemeClass::HangulLv
            } else {
                GraphemeClass::HangulLvt
            }
        }
        _ if is_extended_pictographic(c) => GraphemeClass::ExtendedPictographic,
        _ if c.is_control()
            || matches!(
                u,
                0x00AD | 0x200B | 0x2028..=0x2029 | 0x2060..=0x206F | 0xFEFF
            ) =>
        {
            GraphemeClass::Control
        }
        _ => GraphemeClass::Other,
    }
}

/// Splits `text` into UAX #29 extended grapheme clusters `(byte_start, cluster_str)`.
fn grapheme_indices(text: &str) -> Vec<(usize, &str)> {
    let chars: Vec<(usize, char, GraphemeClass)> = text
        .char_indices()
        .map(|(i, c)| (i, c, grapheme_class(c)))
        .collect();
    if chars.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut start = 0usize;
    let mut ri_odd = chars[0].2 == GraphemeClass::RegionalIndicator;
    let mut ext_pict_state = if chars[0].2 == GraphemeClass::ExtendedPictographic {
        1u8 // seen ExtPict (or ExtPict Extend*)
    } else {
        0u8
    };

    for idx in 1..chars.len() {
        let prev = chars[idx - 1].2;
        let curr = chars[idx].2;

        let should_break = match (prev, curr) {
            // GB3: CR × LF
            (GraphemeClass::Cr, GraphemeClass::Lf) => false,
            // GB4 / GB5: Control | CR | LF breaks both sides
            (GraphemeClass::Control | GraphemeClass::Cr | GraphemeClass::Lf, _)
            | (_, GraphemeClass::Control | GraphemeClass::Cr | GraphemeClass::Lf) => true,
            // GB6-GB8: Hangul syllable sequences
            (
                GraphemeClass::HangulL,
                GraphemeClass::HangulL
                | GraphemeClass::HangulV
                | GraphemeClass::HangulLv
                | GraphemeClass::HangulLvt,
            )
            | (
                GraphemeClass::HangulLv | GraphemeClass::HangulV,
                GraphemeClass::HangulV | GraphemeClass::HangulT,
            )
            | (GraphemeClass::HangulLvt | GraphemeClass::HangulT, GraphemeClass::HangulT) => false,
            // GB9 / GB9a: × (Extend | ZWJ | SpacingMark)
            (_, GraphemeClass::Extend | GraphemeClass::Zwj | GraphemeClass::SpacingMark) => false,
            // GB9b: Prepend ×
            (GraphemeClass::Prepend, _) => false,
            // GB11: ExtPict Extend* ZWJ × ExtPict
            (GraphemeClass::Zwj, GraphemeClass::ExtendedPictographic) if ext_pict_state == 2 => {
                false
            }
            // GB12 / GB13: RI × RI in pairs
            (GraphemeClass::RegionalIndicator, GraphemeClass::RegionalIndicator) if ri_odd => false,
            // GB999: Any ÷ Any
            _ => true,
        };

        if should_break {
            let split_at = chars[idx].0;
            out.push((start, &text[start..split_at]));
            start = split_at;
            ri_odd = curr == GraphemeClass::RegionalIndicator;
            ext_pict_state = if curr == GraphemeClass::ExtendedPictographic {
                1
            } else {
                0
            };
        } else {
            if curr == GraphemeClass::RegionalIndicator {
                ri_odd = !ri_odd;
            } else {
                ri_odd = false;
            }
            ext_pict_state = match (ext_pict_state, curr) {
                (1, GraphemeClass::Extend) => 1,
                (1, GraphemeClass::Zwj) => 2,
                (_, GraphemeClass::ExtendedPictographic) => 1,
                _ => 0,
            };
        }
    }
    out.push((start, &text[start..]));
    out
}

/// Start of the previous extended grapheme cluster before `pos` (0 at start).
fn prev_grapheme(text: &str, pos: usize) -> usize {
    let pos = pos.min(text.len());
    grapheme_indices(&text[..pos])
        .last()
        .map_or(0, |&(at, _)| at)
}

/// End of the next extended grapheme cluster from `pos` (`text.len()` at end).
fn next_grapheme(text: &str, pos: usize) -> usize {
    let pos = pos.min(text.len());
    grapheme_indices(&text[pos..])
        .first()
        .map_or(text.len(), |&(_, g)| pos + g.len())
}

fn is_cjk_ideograph_or_kana(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        0x3040..=0x30FF
            | 0x31F0..=0x31FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0xFF66..=0xFF9F
            | 0x20000..=0x3FFFF
    )
}

fn is_cjk_or_non_aletter_script(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        // Hiragana, CJK Unified/Compat Ideographs, Bopomofo-adjacent, Thai, Lao, Myanmar, Khmer
        0x0E00..=0x0EFF
            | 0x1000..=0x109F
            | 0x1780..=0x17FF
            | 0x3040..=0x309F
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x20000..=0x3FFFF
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WordClass {
    Cr,
    Lf,
    Newline,
    Extend,
    Zwj,
    Format,
    RegionalIndicator,
    Katakana,
    ALetter,
    SingleQuote,
    DoubleQuote,
    MidNumLet,
    MidLetter,
    MidNum,
    Numeric,
    ExtendNumLet,
    WSegSpace,
    Other,
}

fn word_class(c: char) -> WordClass {
    let u = c as u32;
    match c {
        '\r' => WordClass::Cr,
        '\n' => WordClass::Lf,
        '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}' => WordClass::Newline,
        '\u{200D}' => WordClass::Zwj,
        '\'' => WordClass::SingleQuote,
        '"' => WordClass::DoubleQuote,
        '.' | '\u{2018}' | '\u{2019}' | '\u{2024}' | '\u{FE52}' | '\u{FF07}' | '\u{FF0E}' => {
            WordClass::MidNumLet
        }
        ':' | '\u{00B7}' | '\u{0387}' | '\u{05F4}' | '\u{2027}' | '\u{FE13}' | '\u{FE55}'
        | '\u{FF1A}' => WordClass::MidLetter,
        ',' | ';' | '\u{037E}' | '\u{0589}' | '\u{060C}' | '\u{060D}' | '\u{066C}' | '\u{07F8}'
        | '\u{2044}' | '\u{FE10}' | '\u{FE14}' | '\u{FE50}' | '\u{FE54}' | '\u{FF0C}'
        | '\u{FF1B}' => WordClass::MidNum,
        '_'
        | '\u{203F}'
        | '\u{2040}'
        | '\u{2054}'
        | '\u{FE33}'
        | '\u{FE34}'
        | '\u{FE4D}'..='\u{FE4F}'
        | '\u{FF3F}' => WordClass::ExtendNumLet,
        ' ' | '\u{1680}' | '\u{2000}'..='\u{200A}' | '\u{205F}' | '\u{3000}' => {
            WordClass::WSegSpace
        }
        _ if is_regional_indicator(c) => WordClass::RegionalIndicator,
        _ if is_combining_or_extend(c) || is_spacing_mark(c) => WordClass::Extend,
        _ if matches!(u, 0x00AD | 0x200E..=0x200F | 0x2060..=0x206F | 0xFEFF) => WordClass::Format,
        _ if matches!(
            u,
            0x3031..=0x3035 | 0x309B..=0x309C | 0x30A0..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9D
        ) =>
        {
            WordClass::Katakana
        }
        _ if c.is_ascii_digit()
            || matches!(u, 0x0660..=0x0669 | 0x06F0..=0x06F9 | 0x0966..=0x096F | 0xFF10..=0xFF19) =>
        {
            WordClass::Numeric
        }
        _ if c.is_alphabetic() && !is_cjk_or_non_aletter_script(c) => WordClass::ALetter,
        _ => WordClass::Other,
    }
}

fn is_wb4_ignored(wc: WordClass) -> bool {
    matches!(wc, WordClass::Extend | WordClass::Format | WordClass::Zwj)
}

fn is_newline_or_crlf(wc: WordClass) -> bool {
    matches!(wc, WordClass::Cr | WordClass::Lf | WordClass::Newline)
}

/// Splits `text` on UAX #29 word boundaries `(byte_start, segment_str)`.
fn word_bound_indices(text: &str) -> Vec<(usize, &str)> {
    let chars: Vec<(usize, char, WordClass)> = text
        .char_indices()
        .map(|(i, c)| (i, c, word_class(c)))
        .collect();
    if chars.is_empty() {
        return Vec::new();
    }

    // Helper: find the effective class at or before `idx`, ignoring WB4 Extend/Format/ZWJ.
    let prev_effective = |mut i: usize| -> Option<(usize, WordClass)> {
        while is_wb4_ignored(chars[i].2) {
            if i == 0 {
                return None;
            }
            i -= 1;
        }
        if is_newline_or_crlf(chars[i].2) {
            return Some((i, chars[i].2));
        }
        Some((i, chars[i].2))
    };

    // Helper: find the next non-WB4-ignored class strictly after `idx`.
    let next_effective = |mut i: usize| -> Option<WordClass> {
        i += 1;
        while i < chars.len() && is_wb4_ignored(chars[i].2) {
            i += 1;
        }
        chars.get(i).map(|t| t.2)
    };

    let mut out = Vec::new();
    let mut start = 0usize;
    let mut ri_odd = chars[0].2 == WordClass::RegionalIndicator;

    for idx in 1..chars.len() {
        let raw_prev = chars[idx - 1].2;
        let curr = chars[idx].2;

        let should_break = if raw_prev == WordClass::Cr && curr == WordClass::Lf {
            // WB3: CR × LF
            false
        } else if is_newline_or_crlf(raw_prev) || is_newline_or_crlf(curr) {
            // WB3a / WB3b
            true
        } else if raw_prev == WordClass::Zwj && is_extended_pictographic(chars[idx].1) {
            // WB3c: ZWJ × ExtPict
            false
        } else if raw_prev == WordClass::WSegSpace && curr == WordClass::WSegSpace {
            // WB3d: WSegSpace × WSegSpace
            false
        } else if is_wb4_ignored(curr) {
            // WB4: X (Extend | Format | ZWJ)* -> X
            false
        } else {
            let eff_prev = prev_effective(idx - 1);
            match (eff_prev, curr) {
                // WB5: ALetter × ALetter
                (Some((_, WordClass::ALetter)), WordClass::ALetter) => false,
                // WB6: ALetter × (MidLetter | MidNumLet | SingleQuote) ALetter
                (
                    Some((_, WordClass::ALetter)),
                    WordClass::MidLetter | WordClass::MidNumLet | WordClass::SingleQuote,
                ) if next_effective(idx) == Some(WordClass::ALetter) => false,
                // WB7: ALetter (MidLetter | MidNumLet | SingleQuote) × ALetter
                (
                    Some((
                        pi,
                        WordClass::MidLetter | WordClass::MidNumLet | WordClass::SingleQuote,
                    )),
                    WordClass::ALetter,
                ) if pi > 0
                    && prev_effective(pi - 1).is_some_and(|(_, c)| c == WordClass::ALetter) =>
                {
                    false
                }
                // WB8 / WB9 / WB10: Numeric/ALetter combinations
                (
                    Some((_, WordClass::Numeric | WordClass::ALetter)),
                    WordClass::Numeric | WordClass::ALetter,
                ) => false,
                // WB11: Numeric (MidNum | MidNumLet | SingleQuote) × Numeric
                (
                    Some((pi, WordClass::MidNum | WordClass::MidNumLet | WordClass::SingleQuote)),
                    WordClass::Numeric,
                ) if pi > 0
                    && prev_effective(pi - 1).is_some_and(|(_, c)| c == WordClass::Numeric) =>
                {
                    false
                }
                // WB12: Numeric × (MidNum | MidNumLet | SingleQuote) Numeric
                (
                    Some((_, WordClass::Numeric)),
                    WordClass::MidNum | WordClass::MidNumLet | WordClass::SingleQuote,
                ) if next_effective(idx) == Some(WordClass::Numeric) => false,
                // WB13: Katakana × Katakana
                (Some((_, WordClass::Katakana)), WordClass::Katakana) => false,
                // WB13a: (ALetter | Numeric | Katakana | ExtendNumLet) × ExtendNumLet
                (
                    Some((
                        _,
                        WordClass::ALetter
                        | WordClass::Numeric
                        | WordClass::Katakana
                        | WordClass::ExtendNumLet,
                    )),
                    WordClass::ExtendNumLet,
                ) => false,
                // WB13b: ExtendNumLet × (ALetter | Numeric | Katakana)
                (
                    Some((_, WordClass::ExtendNumLet)),
                    WordClass::ALetter | WordClass::Numeric | WordClass::Katakana,
                ) => false,
                // WB15 / WB16: RI × RI in pairs
                (Some((_, WordClass::RegionalIndicator)), WordClass::RegionalIndicator)
                    if ri_odd =>
                {
                    false
                }
                // WB999: Any ÷ Any (each CJK ideograph / Hiragana character is its own word!)
                _ => true,
            }
        };

        if should_break {
            let split_at = chars[idx].0;
            out.push((start, &text[start..split_at]));
            start = split_at;
            ri_odd = curr == WordClass::RegionalIndicator;
        } else if !is_wb4_ignored(curr) {
            if curr == WordClass::RegionalIndicator {
                ri_odd = !ri_odd;
            } else {
                ri_odd = false;
            }
        }
    }
    out.push((start, &text[start..]));
    out
}

/// Has letters or digits (including CJK), matching `cpui-0.1.3/src/edit.rs:136`.
fn is_word(segment: &str) -> bool {
    segment.chars().any(char::is_alphanumeric)
}

/// Start of the previous word, skipping spaces and punctuation (`cpui-0.1.3/src/edit.rs:141`).
fn prev_word(text: &str, pos: usize) -> usize {
    let pos = pos.min(text.len());
    word_bound_indices(&text[..pos])
        .into_iter()
        .rev()
        .find(|(_, w)| is_word(w))
        .map_or(0, |(at, _)| at)
}

/// End of the next word (`cpui-0.1.3/src/edit.rs:150`).
fn next_word(text: &str, pos: usize) -> usize {
    let pos = pos.min(text.len());
    word_bound_indices(&text[pos..])
        .into_iter()
        .find(|(_, w)| is_word(w))
        .map_or(text.len(), |(at, w)| pos + at + w.len())
}

/// The word at `pos` (double click); the last word at the end (`cpui-0.1.3/src/edit.rs:158`).
fn word_at(text: &str, pos: usize) -> Range<usize> {
    let mut last = 0..0;
    for (at, w) in word_bound_indices(text) {
        last = at..at + w.len();
        if pos < at + w.len() {
            break;
        }
    }
    last
}

fn line_bounds(text: &str, pos: usize, multiline: bool) -> (usize, usize) {
    if !multiline {
        return (0, text.len());
    }
    let pos = pos.min(text.len());
    let start = text[..pos].rfind('\n').map_or(0, |i| i + 1);
    let end = text[pos..].find('\n').map_or(text.len(), |rel| pos + rel);
    (start, end)
}

fn move_vertical(text: &str, pos: usize, delta: isize) -> usize {
    let (cur_start, cur_end) = line_bounds(text, pos, true);
    let col_chars = text[cur_start..pos.min(text.len())].chars().count();
    if delta < 0 {
        if cur_start == 0 {
            return 0;
        }
        let prev_end = cur_start - 1;
        let prev_start = text[..prev_end].rfind('\n').map_or(0, |i| i + 1);
        nth_char_byte_offset(&text[prev_start..prev_end], col_chars) + prev_start
    } else {
        if cur_end >= text.len() {
            return text.len();
        }
        let next_start = (cur_end + 1).min(text.len());
        let next_end = text[next_start..]
            .find('\n')
            .map_or(text.len(), |rel| next_start + rel);
        nth_char_byte_offset(&text[next_start..next_end], col_chars) + next_start
    }
}

fn nth_char_byte_offset(line: &str, char_col: usize) -> usize {
    line.char_indices()
        .nth(char_col)
        .map_or(line.len(), |(idx, _)| idx)
}

/// Infers the caret byte position right after CPUI edited `before` into `after` by finding the
/// longest non-overlapping common prefix and common suffix on UTF-8 character boundaries.
fn infer_cursor_from_diff(before: &str, after: &str) -> MirroredCursor {
    let mut prefix = 0;
    for (a, b) in before.chars().zip(after.chars()) {
        if a == b {
            prefix += a.len_utf8();
        } else {
            break;
        }
    }
    let rem_before = &before[prefix..];
    let rem_after = &after[prefix..];
    let mut suffix = 0;
    for (a, b) in rem_before.chars().rev().zip(rem_after.chars().rev()) {
        if a == b {
            suffix += a.len_utf8();
        } else {
            break;
        }
    }
    MirroredCursor::at(after.len().saturating_sub(suffix))
}

// ---------------------------------------------------------------------------
// Per-thread Win32 `WH_GETMESSAGE` hook for exact same-frame event ordering
// ---------------------------------------------------------------------------

#[cfg(windows)]
#[allow(unsafe_code)]
mod win32_hook {
    use std::cell::Cell;
    use std::ffi::c_void;

    use super::FramePressInputOrder;

    type Hhook = *mut c_void;
    type Hinstance = *mut c_void;
    type Hwnd = *mut c_void;
    type Dword = u32;
    type Bool = i32;
    type HookProc = unsafe extern "system" fn(code: i32, wparam: usize, lparam: isize) -> isize;

    const WH_GETMESSAGE: i32 = 3;
    const PM_REMOVE: usize = 0x0001;

    const WM_KEYDOWN: u32 = 0x0100;
    const WM_CHAR: u32 = 0x0102;
    const WM_UNICHAR: u32 = 0x0109;
    const WM_IME_COMPOSITION: u32 = 0x010F;
    const WM_LBUTTONDOWN: u32 = 0x0201;
    const WM_LBUTTONDBLCLK: u32 = 0x0203;
    const WM_IME_CHAR: u32 = 0x0286;

    const GCS_RESULTSTR: isize = 0x0800;
    const UNICODE_NOCHAR: usize = 0xFFFF;

    const VK_BACK: usize = 0x08;
    const VK_RETURN: usize = 0x0D;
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
    }

    #[derive(Clone, Copy, Default)]
    struct ThreadHookState {
        hook: Hhook,
        ref_count: usize,
        saw_lbuttondown: bool,
        saw_edit_before_press: bool,
        saw_edit_after_press: bool,
    }

    thread_local! {
        static STATE: Cell<ThreadHookState> = const {
            Cell::new(ThreadHookState {
                hook: std::ptr::null_mut(),
                ref_count: 0,
                saw_lbuttondown: false,
                saw_edit_before_press: false,
                saw_edit_after_press: false,
            })
        };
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
                let mut state = cell.get();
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
                    state.saw_lbuttondown = false;
                    state.saw_edit_before_press = false;
                    state.saw_edit_after_press = false;
                }
                state.ref_count += 1;
                cell.set(state);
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
            STATE.with(|cell| {
                let mut state = cell.get();
                if state.ref_count == 0 {
                    return;
                }
                state.ref_count -= 1;
                if state.ref_count == 0 && !state.hook.is_null() {
                    let hook = state.hook;
                    state.hook = std::ptr::null_mut();
                    state.saw_lbuttondown = false;
                    state.saw_edit_before_press = false;
                    state.saw_edit_after_press = false;
                    cell.set(state);
                    unsafe {
                        let _ = UnhookWindowsHookEx(hook);
                    }
                } else {
                    cell.set(state);
                }
            });
        }
    }

    /// Consumes and resets the current frame's observed Win32 message arrival order.
    pub(super) fn take_frame_order() -> Option<FramePressInputOrder> {
        STATE.with(|cell| {
            let mut state = cell.get();
            let order = if state.saw_lbuttondown {
                if !state.saw_edit_before_press && state.saw_edit_after_press {
                    Some(FramePressInputOrder::PressBeforeEdits)
                } else if state.saw_edit_before_press {
                    Some(FramePressInputOrder::EditsBeforePress)
                } else {
                    None
                }
            } else {
                None
            };
            state.saw_lbuttondown = false;
            state.saw_edit_before_press = false;
            state.saw_edit_after_press = false;
            cell.set(state);
            order
        })
    }

    fn is_text_edit_keydown(vk: usize) -> bool {
        // SAFETY: `GetKeyState` queries the current thread's message-queue key state safely.
        let ctrl_down = unsafe { GetKeyState(VK_CONTROL) } < 0;
        let alt_down = unsafe { GetKeyState(VK_MENU) } < 0;
        if matches!(
            vk,
            VK_BACK
                | VK_RETURN
                | VK_SPACE
                | VK_END
                | VK_HOME
                | VK_LEFT
                | VK_UP
                | VK_RIGHT
                | VK_DOWN
                | VK_DELETE
        ) {
            return true;
        }
        if ctrl_down && !alt_down {
            // Ctrl+A (SelectAll), Ctrl+X (Cut), Ctrl+V (Paste).
            return matches!(vk, 0x41 | 0x56 | 0x58);
        }
        if !ctrl_down && !alt_down {
            return matches!(
                vk,
                0x30..=0x39 // 0..9
                    | 0x41..=0x5A // A..Z
                    | 0x60..=0x6F // Numpad digits & operators
                    | 0xBA..=0xC0 // OEM punctuation
                    | 0xDB..=0xDF // OEM brackets/quotes
                    | 0xE2
            );
        }
        false
    }

    unsafe extern "system" fn get_message_hook_proc(
        code: i32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        if code >= 0 && (wparam & PM_REMOVE) != 0 && lparam != 0 {
            // SAFETY: Win32 guarantees `lparam` points to a valid `MSG` when `code >= 0` in
            // `WH_GETMESSAGE`.
            let msg = unsafe { &*(lparam as *const Msg) };
            let is_press = matches!(msg.message, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK);
            let is_edit = match msg.message {
                WM_CHAR | WM_IME_CHAR => msg.wparam >= 0x20 && msg.wparam != 0x7F,
                WM_UNICHAR => {
                    msg.wparam != UNICODE_NOCHAR && msg.wparam >= 0x20 && msg.wparam != 0x7F
                }
                WM_IME_COMPOSITION => (msg.lparam & GCS_RESULTSTR) != 0,
                WM_KEYDOWN => is_text_edit_keydown(msg.wparam),
                _ => false,
            };
            if is_press || is_edit {
                STATE.with(|cell| {
                    let mut state = cell.get();
                    if is_press {
                        state.saw_lbuttondown = true;
                    } else if state.saw_lbuttondown {
                        state.saw_edit_after_press = true;
                    } else {
                        state.saw_edit_before_press = true;
                    }
                    cell.set(state);
                });
            }
        }
        // SAFETY: Always chain to the next hook in the Win32 hook chain.
        unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
    }
}

#[cfg(test)]
mod tests {
    use cpui::{Input, Key};

    use super::{
        MirroredCursor, apply_input_to_buffer, infer_cursor_from_diff, next_grapheme, next_word,
        prev_grapheme, prev_word, word_at,
    };

    #[test]
    fn replay_inserts_at_mid_cursor_replaces_select_all_and_handles_backspace_delete() {
        // 1. Mid-string insert: "ABCD" with caret moved left 2 -> "AB尾CD"
        let mut buf = "ABCD".to_string();
        let mut cur = MirroredCursor::at(buf.len());
        let mut nav = Input::default();
        nav.keys.extend([Key::Left, Key::Left]);
        let nav_out = apply_input_to_buffer(&mut buf, &mut cur, &nav, false, None);
        assert!(!nav_out.changed);
        assert_eq!(cur, MirroredCursor::at(2));

        let mut type_tail = Input::default();
        type_tail.text = "尾".to_string();
        let out = apply_input_to_buffer(&mut buf, &mut cur, &type_tail, false, None);
        assert!(out.changed);
        assert_eq!(buf, "AB尾CD");
        assert_eq!(cur, MirroredCursor::at(2 + "尾".len()));

        // 2. SelectAll + replace with "ZZ" -> "ZZ"
        let mut sel_all = Input::default();
        sel_all.keys.push(Key::SelectAll);
        apply_input_to_buffer(&mut buf, &mut cur, &sel_all, false, None);
        assert_eq!(cur, MirroredCursor::span(0, buf.len()));

        let mut replace_zz = Input::default();
        replace_zz.text = "ZZ".to_string();
        let out = apply_input_to_buffer(&mut buf, &mut cur, &replace_zz, false, None);
        assert!(out.changed);
        assert_eq!(buf, "ZZ");
        assert_eq!(cur, MirroredCursor::at(2));

        // 3. Caret before 'D' in "ABCD" + Backspace -> "ABD"
        let mut buf = "ABCD".to_string();
        let mut cur = MirroredCursor::at(4);
        let mut left_one = Input::default();
        left_one.keys.push(Key::Left);
        apply_input_to_buffer(&mut buf, &mut cur, &left_one, false, None);
        assert_eq!(cur, MirroredCursor::at(3));

        let mut bs = Input::default();
        bs.keys.push(Key::Backspace);
        let out = apply_input_to_buffer(&mut buf, &mut cur, &bs, false, None);
        assert!(out.changed);
        assert_eq!(buf, "ABD");
        assert_eq!(cur, MirroredCursor::at(2));

        // 4. Delete forward removes 'D' -> "AB"
        let mut del = Input::default();
        del.keys.push(Key::Delete);
        let out = apply_input_to_buffer(&mut buf, &mut cur, &del, false, None);
        assert!(out.changed);
        assert_eq!(buf, "AB");
        assert_eq!(cur, MirroredCursor::at(2));
    }

    #[test]
    fn grapheme_and_unicode_word_boundaries_match_cpui_editor_rules() {
        // 1. Combining character: "Cafe\u{0301}" -> Backspace removes whole "e\u{0301}" cluster.
        let mut combining = "Cafe\u{0301}".to_string();
        assert_eq!(prev_grapheme(&combining, combining.len()), 3);
        assert_eq!(next_grapheme(&combining, 3), combining.len());
        let mut cur = MirroredCursor::at(combining.len());
        let mut bs = Input::default();
        bs.keys.push(Key::Backspace);
        apply_input_to_buffer(&mut combining, &mut cur, &bs, false, None);
        assert_eq!(combining, "Caf");
        assert_eq!(cur, MirroredCursor::at(3));

        // 2. Emoji skin-tone modifier + ZWJ sequence: removed atomically as one grapheme.
        let mut emoji = "a👍🏽b".to_string();
        let mut cur = MirroredCursor::at(emoji.len() - 1);
        apply_input_to_buffer(&mut emoji, &mut cur, &bs, false, None);
        assert_eq!(emoji, "ab");
        assert_eq!(cur, MirroredCursor::at(1));

        let mut zwj = "x👨‍👩‍👧y".to_string();
        let mut cur = MirroredCursor::at(zwj.len() - 1);
        apply_input_to_buffer(&mut zwj, &mut cur, &bs, false, None);
        assert_eq!(zwj, "xy");
        assert_eq!(cur, MirroredCursor::at(1));

        // 3. CJK word boundaries: each Han character is its own UAX #29 word segment.
        let cjk = "管理软件测试";
        assert_eq!(prev_word(cjk, cjk.len()), "管理软件测".len());
        assert_eq!(prev_word(cjk, "管理软件测".len()), "管理软件".len());
        assert_eq!(next_word(cjk, 0), "管".len());
        assert_eq!(word_at(cjk, "管".len()), "管".len().."管理".len());

        // 4. Mixed CJK + ASCII + digits + English punctuation.
        let mixed = "项目ABC123测试";
        assert_eq!(prev_word(mixed, mixed.len()), "项目ABC123测".len());
        assert_eq!(prev_word(mixed, "项目ABC123测".len()), "项目ABC123".len());
        assert_eq!(prev_word(mixed, "项目ABC123".len()), "项目".len());
        assert_eq!(prev_word(mixed, "项目".len()), "项".len());
        assert_eq!(prev_word(mixed, "项".len()), 0);

        let eng = "hello, big world";
        assert_eq!(next_word(eng, 0), 5);
        assert_eq!(next_word(eng, 5), 10);
        assert_eq!(prev_word(eng, eng.len()), 11);
        assert_eq!(prev_word(eng, 11), 7);
        assert_eq!(word_at(eng, 8), 7..10);
        assert_eq!(word_at(eng, eng.len()), 11..16);
    }

    #[test]
    fn infer_cursor_from_diff_resyncs_mid_edit_and_cjk_boundaries() {
        assert_eq!(
            infer_cursor_from_diff("ABCD", "AXBCD"),
            MirroredCursor::at(2)
        );
        assert_eq!(infer_cursor_from_diff("ABCD", "ACD"), MirroredCursor::at(1));
        assert_eq!(
            infer_cursor_from_diff("项目A", "项目尾A"),
            MirroredCursor::at("项目尾".len())
        );
    }

    #[cfg(windows)]
    #[test]
    fn win32_hook_guard_installs_reference_counted_and_drains_cleanly() {
        use super::win32_hook;

        let g1 = win32_hook::HookGuard::install().expect("first hook install should succeed");
        let g2 = win32_hook::HookGuard::install().expect("nested hook install should share guard");
        assert_eq!(win32_hook::take_frame_order(), None);
        drop(g2);
        assert_eq!(win32_hook::take_frame_order(), None);
        drop(g1);
    }
}
