//! In-app keyboard shortcut reference, opened with `F1` or `Ctrl+/` (`⌘/` on macOS).
//!
//! Rows come from [`SHORTCUT_SPECS`] and, for rebindable commands, from the live [`Keymap`], so
//! the reference shows exactly the keys that work and names them the platform's way (`Ctrl+K` on
//! Windows and Linux, `⌘K` on macOS) through CPUI's own [`Shortcut`] formatting.

use cpui::{Key, Keymap, Shortcut, Ui};

use crate::theme::Palette;
use crate::views::{AppCommand, SHORTCUT_SPECS, ShortcutGroup};

/// [`Ui::open_dialog`] key of the shortcut reference dialog.
pub(crate) const SHORTCUT_DIALOG_KEY: &str = "fovea-shortcut-reference";

/// Title of the reference dialog, which also names it for assistive technology.
pub const SHORTCUT_DIALOG_TITLE: &str = "键盘快捷键";

/// One line of the shortcut reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutRow {
    /// What the keys do, in Simplified Chinese.
    pub description: &'static str,
    /// The keymap command, or `None` for a key the shell reads directly.
    pub command: Option<AppCommand>,
    /// Platform-formatted key labels, such as `Ctrl+Shift+N` or `⇧⌘N`.
    pub keys: Vec<String>,
}

/// Groups the shortcut reference rows by area, in display order.
///
/// Command keys are read from `keymap` (the one CPUI dispatches with), so a command without any
/// key on this platform is left out rather than shown with a key that does nothing. Fixed keys
/// come from [`SHORTCUT_SPECS`]. Groups without rows are left out.
pub fn shortcut_reference_rows(keymap: &Keymap) -> Vec<(ShortcutGroup, Vec<ShortcutRow>)> {
    ShortcutGroup::ALL
        .iter()
        .filter_map(|&group| {
            let rows: Vec<ShortcutRow> = SHORTCUT_SPECS
                .iter()
                .filter(|spec| spec.group == group)
                .filter_map(|spec| {
                    let keys: Vec<String> = match spec.command {
                        Some(command) => keymap.keys(command).map(|key| key.to_string()).collect(),
                        None => spec
                            .keys_for(cfg!(target_os = "macos"))
                            .iter()
                            .filter_map(|key| Shortcut::parse(key))
                            .map(|key| key.to_string())
                            .collect(),
                    };
                    (!keys.is_empty()).then_some(ShortcutRow {
                        description: spec.description,
                        command: spec.command,
                        keys,
                    })
                })
                .collect();
            (!rows.is_empty()).then_some((group, rows))
        })
        .collect()
}

/// Rows one `PageUp` / `PageDown` moves the reading cursor of the reference.
const PAGE_ROWS: usize = 8;

/// Moves the reading cursor of a list of `total` rows by the navigation keys pressed this pass.
///
/// CPUI scroll areas do not scroll from the keyboard, so the reference keeps its own cursor and
/// scrolls the cursor row into view. The first key press starts at the top. Returns whether the
/// cursor moved.
fn move_reading_cursor(ui: &Ui<'_>, cursor: &mut Option<usize>, total: usize) -> bool {
    let Some(last) = total.checked_sub(1) else {
        return false;
    };
    let before = *cursor;
    for &key in &ui.input().keys {
        let current = cursor.unwrap_or(0);
        let next = match key {
            Key::Down if cursor.is_none() => 0,
            Key::Down => current + 1,
            Key::Up => current.saturating_sub(1),
            Key::PageDown => current + PAGE_ROWS,
            Key::PageUp => current.saturating_sub(PAGE_ROWS),
            Key::Home => 0,
            Key::End => last,
            _ => continue,
        };
        *cursor = Some(next.min(last));
    }
    *cursor != before
}

/// Declares the modal shortcut reference dialog; call it on every pass so CPUI keeps it open.
///
/// While it is open CPUI keeps the keyboard inside it: commands outside the dialog stay inert,
/// `Escape` or a click on the scrim closes it, and the reference's own command (`F1` / `Ctrl+/`)
/// closes it again. Focus returns to whatever held it before, such as a half-typed input.
/// `Up` / `Down` / `PageUp` / `PageDown` / `Home` / `End` move `cursor`, the highlighted row kept
/// in view, so the whole list can be read without a mouse.
pub(crate) fn render_shortcut_reference_dialog(
    ui: &mut Ui<'_>,
    palette: &Palette,
    cursor: &mut Option<usize>,
) {
    ui.dialog(SHORTCUT_DIALOG_KEY)
        .title(SHORTCUT_DIALOG_TITLE)
        .children(|ui| {
            if ui.action(AppCommand::ShowShortcuts) {
                ui.close_dialog(SHORTCUT_DIALOG_KEY);
                ui.request_repaint();
            }

            ui.text(
                "Windows 与 Linux 使用 Ctrl，macOS 使用 ⌘。在输入框中打字时，\
                 Delete、方向键等单键不会触发命令。用方向键或 PageUp / PageDown 浏览本列表。",
            )
            .text_size(12)
            .text_color(palette.text_muted);

            let groups = shortcut_reference_rows(ui.keymap());
            let total = groups.iter().map(|(_, rows)| rows.len()).sum();
            let moved = move_reading_cursor(ui, cursor, total);
            let mut index = 0;
            for (group, rows) in groups {
                ui.column().w_fill().gap(4).children(|ui| {
                    ui.text(group.title())
                        .text_size(12)
                        .font_semibold()
                        .text_color(palette.text_secondary);
                    for row in rows {
                        let current = *cursor == Some(index);
                        let (_, resp) = ui
                            .row()
                            .w_fill()
                            .px(4)
                            .gap(8)
                            .items_center()
                            .rounded(4)
                            .when(current, |s| s.bg(palette.outline_selected_bg))
                            .children_with_response(|ui| {
                                ui.text(row.description)
                                    .text_size(13)
                                    .text_color(palette.text_primary)
                                    .w_fill();
                                ui.row().gap(4).items_center().children(|ui| {
                                    for (idx, key) in row.keys.iter().enumerate() {
                                        if idx > 0 {
                                            ui.text("/")
                                                .text_size(11)
                                                .text_color(palette.text_muted);
                                        }
                                        ui.kbd(key);
                                    }
                                });
                            });
                        if current && moved {
                            ui.scroll_into_view(&resp);
                        }
                        index += 1;
                    }
                });
            }

            ui.row().w_fill().items_center().children(|ui| {
                ui.spacer();
                if ui
                    .button("关闭")
                    .outline()
                    .small()
                    .aria_label("关闭快捷键参考")
                    .clicked()
                {
                    ui.close_dialog(SHORTCUT_DIALOG_KEY);
                }
            });
        });
}

#[cfg(test)]
mod tests {
    use cpui::Action;

    use super::shortcut_reference_rows;
    use crate::views::{AppCommand, SHORTCUT_SPECS, ShortcutGroup, default_keymap};

    #[test]
    fn reference_rows_list_every_bound_command_with_its_live_keys() {
        let keymap = default_keymap();
        let groups = shortcut_reference_rows(&keymap);

        let shown_groups: Vec<ShortcutGroup> = groups.iter().map(|(group, _)| *group).collect();
        assert_eq!(shown_groups, ShortcutGroup::ALL.to_vec());

        for &command in AppCommand::all() {
            let row = groups
                .iter()
                .flat_map(|(_, rows)| rows)
                .find(|row| row.command == Some(command))
                .unwrap_or_else(|| panic!("{command:?} is missing from the reference"));
            let live: Vec<String> = keymap.keys(command).map(|key| key.to_string()).collect();
            assert_eq!(row.keys, live, "{command:?} must show its live keys");
        }

        let rows: usize = groups.iter().map(|(_, rows)| rows.len()).sum();
        assert_eq!(rows, SHORTCUT_SPECS.len(), "every spec line is shown");
    }

    #[test]
    fn reference_follows_a_rebound_keymap_and_hides_unbound_commands() {
        let (keymap, problems) =
            default_keymap().with_overrides::<AppCommand>("toggle-task-complete = mod-shift-j\n");
        assert!(problems.is_empty(), "{problems:?}");
        let (keymap, problems) = keymap.with_overrides::<AppCommand>("export-data =\n");
        assert!(problems.is_empty(), "{problems:?}");

        let groups = shortcut_reference_rows(&keymap);
        let rows: Vec<_> = groups.iter().flat_map(|(_, rows)| rows).collect();
        let complete = rows
            .iter()
            .find(|row| row.command == Some(AppCommand::ToggleTaskComplete))
            .expect("rebound command is listed");
        assert_eq!(
            complete.keys,
            vec![cpui::Shortcut::command('j').shift().to_string()]
        );
        assert!(
            rows.iter()
                .all(|row| row.command != Some(AppCommand::ExportData)),
            "a command without keys must not be listed with a dead key"
        );
    }
}
