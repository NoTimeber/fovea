//! Unified focus, cursor/selection mirroring, same-frame blur replay, and cross-input click
//! isolation for every editable text input in Fovea.
//!
//! CPUI 0.1.3 processes widgets strictly in declaration order within a build pass:
//! 1. When a pass carries both a pointer press outside the previously focused input `A` and queued
//!    text/editing keys, any focusable widget (such as an earlier `TextInput` `B` or built-in
//!    `ui.button`) steals `ctx.focus` before `A` runs, causing CPUI to skip `A`'s `Editor::keys()`.
//! 2. Conversely, when another `TextInput` `B` is clicked on the same pass as pending text/editing
//!    keys meant for `A`, CPUI assigns focus to `B` and immediately feeds `A`'s pending input into
//!    `B` (causing either cross-field leakage or double-writing).
//!
//! [`TextEditTracker`] eliminates both failure modes uniformly across all 15 text inputs in the
//! application by:
//! - Mirroring the active input's `(anchor, caret)` selection across frames (resyncing from exact
//!   string diffs whenever pointer clicks or clipboard edits diverge from key-based tracking).
//! - Isolating any newly clicked input `B` on a same-frame text+press pass with a shadow buffer so
//!   CPUI grants focus to `B` for subsequent passes while leaving `B`'s real draft untouched.
//! - Replaying the queued text/editing keys onto `A` at its exact mirrored `(anchor, caret)` when
//!   an earlier widget stole focus from `A` before `A` ran.

use std::ops::Range;

use cpui::{Input, Key, Response, Ui};
use uuid::Uuid;

/// Stable logical identity for every editable text input in the Fovea desktop shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

/// Result returned by [`TextEditTracker::show`].
pub struct TrackedInputOutcome {
    pub response: Response,
    /// True if the field's real draft string changed on this pass (via CPUI or blur replay).
    pub changed: bool,
    /// True if Enter submitted this single-line input (via CPUI or blur replay).
    pub submitted: bool,
    /// True if this field held focus on the previous pass and no longer holds focus on this pass.
    pub blurred: bool,
    /// True if this field holds focus on this pass (`response.focused()`).
    pub focused: bool,
}

/// Outcome of applying queued text and editing keys to a draft buffer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ReplayOutcome {
    changed: bool,
    submitted: bool,
}

/// Application-wide focus, cursor mirror, and cross-input isolation state across build passes.
#[derive(Debug, Clone, Default)]
pub struct TextEditTracker {
    /// Field that held focus at the end of the previous build pass.
    prev_focused: Option<TextFieldKey>,
    /// Mirrored selection of `prev_focused`.
    cursor: MirroredCursor,
    /// Field reporting `focused == true` during the current build pass.
    current_focused: Option<TextFieldKey>,
    /// Mirrored selection updated for `current_focused` during the current build pass.
    current_cursor: MirroredCursor,
    /// True on a pass carrying both `input.pressed` and text/editing keys while `prev_focused` is
    /// set: newly clicked inputs are isolated and `prev_focused` replays if blurred prematurely.
    cross_input_press_active: bool,
    /// Ensures `prev_focused` applies queued text/editing keys at most once per pass.
    prev_focused_consumed_edit: bool,
}

impl TextEditTracker {
    /// Must be called once at the start of every [`cpui::App::ui`] build pass.
    pub fn begin_pass(&mut self, ui: &Ui<'_>) {
        let input = ui.input();
        self.cross_input_press_active =
            self.prev_focused.is_some() && input.pressed && has_text_edit_input(input);
        self.prev_focused_consumed_edit = false;
        self.current_focused = None;
        self.current_cursor = MirroredCursor::default();
    }

    /// Must be called once at the end of every [`cpui::App::ui`] build pass.
    pub fn end_pass(&mut self) {
        self.prev_focused = self.current_focused;
        self.cursor = if self.current_focused.is_some() {
            self.current_cursor
        } else {
            MirroredCursor::default()
        };
        self.cross_input_press_active = false;
        self.prev_focused_consumed_edit = false;
    }

    /// Renders a tracked `TextInput` or `Textarea` through `build`, enforcing:
    /// 1. Cross-input click isolation when another field held focus on the previous pass and this
    ///    pass carries both `input.pressed` and text/editing keys.
    /// 2. Exact `(anchor, caret)` cursor mirroring while focused (with automatic diff resync).
    /// 3. Exact same-frame blur replay when an earlier widget stole focus before this field ran.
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
        let was_focused = self.prev_focused == Some(key);
        let isolate = self.cross_input_press_active && !was_focused;

        if isolate {
            let mut shadow = draft.clone();
            let response = build(ui, &mut shadow);
            return TrackedInputOutcome {
                focused: response.focused(),
                response,
                changed: false,
                submitted: false,
                blurred: false,
            };
        }

        let before = draft.clone();
        let response = build(ui, draft);
        let now_focused = response.focused();
        let blurred = was_focused && !now_focused;
        let mut changed = *draft != before || response.changed();
        let mut submitted = response.submitted();

        if now_focused {
            let mut next_cursor = if was_focused {
                self.cursor.clamp(&before)
            } else {
                MirroredCursor::at(before.len())
            };
            let input = ui.input();
            if has_text_edit_input(input) {
                let mut simulated = before.clone();
                let mut sim_cursor = next_cursor;
                let _ = apply_input_to_buffer(&mut simulated, &mut sim_cursor, input, multiline);
                if simulated == *draft {
                    next_cursor = sim_cursor;
                } else {
                    next_cursor = infer_cursor_from_diff(&before, draft);
                }
                if was_focused {
                    self.prev_focused_consumed_edit = true;
                }
            } else if *draft != before {
                next_cursor = infer_cursor_from_diff(&before, draft);
            } else if !was_focused {
                next_cursor = MirroredCursor::at(draft.len());
            } else {
                next_cursor = next_cursor.clamp(draft);
            }
            self.current_focused = Some(key);
            self.current_cursor = next_cursor;
        } else if blurred && self.cross_input_press_active && !self.prev_focused_consumed_edit {
            let mut cursor = self.cursor.clamp(draft);
            let replay = apply_input_to_buffer(draft, &mut cursor, ui.input(), multiline);
            self.prev_focused_consumed_edit = true;
            changed |= replay.changed;
            submitted |= replay.submitted;
        }

        TrackedInputOutcome {
            response,
            changed,
            submitted,
            blurred,
            focused: now_focused,
        }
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
                    let pos = prev_char(text, cursor.caret);
                    cursor.move_to(pos, shift);
                }
            }
            Key::Right => {
                if cursor.has_selection() && !shift {
                    let end = cursor.selection().end;
                    cursor.move_to(end, false);
                } else {
                    let pos = next_char(text, cursor.caret);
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
                let (start, _) = line_bounds(text, cursor.caret, multiline);
                cursor.move_to(start, shift);
            }
            Key::End => {
                let (_, end) = line_bounds(text, cursor.caret, multiline);
                cursor.move_to(end, shift);
            }
            Key::Up => {
                if multiline {
                    let pos = move_vertical(text, cursor.caret, -1);
                    cursor.move_to(pos, shift);
                } else {
                    cursor.move_to(0, shift);
                }
            }
            Key::Down => {
                if multiline {
                    let pos = move_vertical(text, cursor.caret, 1);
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
        cursor.anchor = prev_char(text, cursor.caret);
    }
    delete_selection(text, cursor)
}

fn delete_forward(text: &mut String, cursor: &mut MirroredCursor) -> bool {
    if !cursor.has_selection() {
        cursor.anchor = next_char(text, cursor.caret);
    }
    delete_selection(text, cursor)
}

fn prev_char(text: &str, pos: usize) -> usize {
    let pos = pos.min(text.len());
    text[..pos].char_indices().next_back().map_or(0, |(i, _)| i)
}

fn next_char(text: &str, pos: usize) -> usize {
    let pos = pos.min(text.len());
    text[pos..]
        .chars()
        .next()
        .map_or(text.len(), |c| pos + c.len_utf8())
}

fn prev_word(text: &str, pos: usize) -> usize {
    let pos = pos.min(text.len());
    let mut chars = text[..pos].char_indices().rev().peekable();
    while chars.peek().is_some_and(|&(_, c)| !c.is_alphanumeric()) {
        chars.next();
    }
    let mut start = 0;
    let mut saw_word = false;
    for (idx, c) in chars {
        if c.is_alphanumeric() {
            start = idx;
            saw_word = true;
        } else if saw_word {
            break;
        }
    }
    if saw_word { start } else { 0 }
}

fn next_word(text: &str, pos: usize) -> usize {
    let pos = pos.min(text.len());
    let mut chars = text[pos..].char_indices().peekable();
    while chars.peek().is_some_and(|&(_, c)| !c.is_alphanumeric()) {
        chars.next();
    }
    let mut end = text.len();
    let mut saw_word = false;
    for (rel, c) in chars {
        if c.is_alphanumeric() {
            end = pos + rel + c.len_utf8();
            saw_word = true;
        } else if saw_word {
            break;
        }
    }
    if saw_word { end } else { text.len() }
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

#[cfg(test)]
mod tests {
    use cpui::{Input, Key};

    use super::{MirroredCursor, apply_input_to_buffer, infer_cursor_from_diff};

    #[test]
    fn replay_inserts_at_mid_cursor_replaces_select_all_and_handles_backspace_delete() {
        // 1. Mid-string insert: "ABCD" with caret moved left 2 -> "AB尾CD"
        let mut buf = "ABCD".to_string();
        let mut cur = MirroredCursor::at(buf.len());
        let mut nav = Input::default();
        nav.keys.extend([Key::Left, Key::Left]);
        let nav_out = apply_input_to_buffer(&mut buf, &mut cur, &nav, false);
        assert!(!nav_out.changed);
        assert_eq!(cur, MirroredCursor::at(2));

        let mut type_tail = Input::default();
        type_tail.text = "尾".to_string();
        let out = apply_input_to_buffer(&mut buf, &mut cur, &type_tail, false);
        assert!(out.changed);
        assert_eq!(buf, "AB尾CD");
        assert_eq!(cur, MirroredCursor::at(2 + "尾".len()));

        // 2. SelectAll + replace with "ZZ" -> "ZZ"
        let mut sel_all = Input::default();
        sel_all.keys.push(Key::SelectAll);
        apply_input_to_buffer(&mut buf, &mut cur, &sel_all, false);
        assert_eq!(cur, MirroredCursor::span(0, buf.len()));

        let mut replace_zz = Input::default();
        replace_zz.text = "ZZ".to_string();
        let out = apply_input_to_buffer(&mut buf, &mut cur, &replace_zz, false);
        assert!(out.changed);
        assert_eq!(buf, "ZZ");
        assert_eq!(cur, MirroredCursor::at(2));

        // 3. Caret before 'D' in "ABCD" + Backspace -> "ABD"
        let mut buf = "ABCD".to_string();
        let mut cur = MirroredCursor::at(4);
        let mut left_one = Input::default();
        left_one.keys.push(Key::Left);
        apply_input_to_buffer(&mut buf, &mut cur, &left_one, false);
        assert_eq!(cur, MirroredCursor::at(3));

        let mut bs = Input::default();
        bs.keys.push(Key::Backspace);
        let out = apply_input_to_buffer(&mut buf, &mut cur, &bs, false);
        assert!(out.changed);
        assert_eq!(buf, "ABD");
        assert_eq!(cur, MirroredCursor::at(2));

        // 4. Delete forward removes 'D' -> "AB"
        let mut del = Input::default();
        del.keys.push(Key::Delete);
        let out = apply_input_to_buffer(&mut buf, &mut cur, &del, false);
        assert!(out.changed);
        assert_eq!(buf, "AB");
        assert_eq!(cur, MirroredCursor::at(2));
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
}
