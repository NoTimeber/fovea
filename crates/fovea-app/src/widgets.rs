//! Custom OmniFocus 4-styled immediate-mode widgets built on CPUI's `Canvas` and `Painter`.

use cpui::accesskit::Role;
use cpui::{
    Canvas, Color, CursorIcon, Font, FontWeight, IconName, Key, Painter, Rect, Response, Sizing, Ui,
};
use fovea_core::{
    EffectiveTaskAttributes, InheritanceSource, Task, TaskLifecycleStatus, TaskUrgency,
};

use crate::theme::Palette;
use crate::views::BuiltInView;

/// Fixed logical width of the left narrow colored icon rail (`68~74px`).
pub const ICON_RAIL_WIDTH: f32 = 72.0;

/// Height of the unified top toolbar.
pub const TOP_TOOLBAR_HEIGHT: f32 = 54.0;

/// Returns whether a focusable canvas button was activated by mouse click or Space/Enter.
pub fn canvas_activated(ui: &Ui<'_>, response: &Response, disabled: bool) -> bool {
    !disabled
        && (response.clicked()
            || ui.key_pressed_on(response, Key::Space)
            || ui.key_pressed_on(response, Key::Enter))
}

/// Returns `true` when this pass carries both a pointer press and pending text/editing key
/// input — in that case, shell buttons built before focused text inputs skip stealing focus on
/// this pass so the focused `TextInput` consumes its trailing text/IME commit at the exact caret
/// position before losing focus at the end of the pass.
pub(crate) fn defer_button_focus_for_pending_text(ui: &Ui<'_>) -> bool {
    let input = ui.input();
    input.pressed && crate::text_edit::has_text_edit_input(input)
}

/// Creates a focusable canvas button that yields focus-stealing on passes carrying both a mouse
/// press and queued text/editing keys so downstream text inputs never lose same-frame trailing input.
///
/// Note: in CPUI 0.1.3 (`canvas.rs:402`), `Canvas::keys(...)` unconditionally sets
/// `self.focusable = true`, so both `.focusable()` and `.keys(...)` must be skipped when deferring.
pub(crate) fn focusable_button_canvas<'u, 'a>(
    ui: &'u mut Ui<'a>,
    width: impl Into<Sizing>,
    height: impl Into<Sizing>,
    keys: &[Key],
) -> Canvas<'u, 'a> {
    let defer_focus = defer_button_focus_for_pending_text(ui);
    let canvas = ui.canvas(width, height);
    if defer_focus {
        canvas
    } else {
        canvas.focusable().keys(keys)
    }
}

/// Top toolbar button featuring a crisp top icon and centered 11px micro-label underneath,
/// returning the underlying [`Response`] so callers can anchor a [`cpui::Popover`] directly to it.
#[allow(clippy::too_many_arguments)]
pub fn toolbar_button_response(
    ui: &mut Ui<'_>,
    palette: &Palette,
    icon: IconName,
    label: &str,
    width: f32,
    active: bool,
    disabled: bool,
    tooltip: &str,
) -> Response {
    const HEIGHT: f32 = 44.0;
    let resp = focusable_button_canvas(ui, width, HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(label)
        .rounded(6)
        .paint(|p| {
            let hovered = !disabled && p.response().hovered();
            let pressed = !disabled && p.response().pressed();
            let bg: Option<Color> = if active {
                Some(if pressed {
                    palette
                        .toolbar_active_bg
                        .mix(palette.toolbar_active_fg, 0.16)
                } else if hovered {
                    palette
                        .toolbar_active_bg
                        .mix(palette.toolbar_active_fg, 0.08)
                } else {
                    palette.toolbar_active_bg
                })
            } else if pressed {
                Some(palette.toolbar_pressed)
            } else if hovered {
                Some(palette.toolbar_hover)
            } else {
                None
            };
            if let Some(fill) = bg {
                p.rounded(Rect::new(0.0, 0.0, width, HEIGHT), 6.0, fill);
            }

            let icon_color = if disabled {
                palette.toolbar_icon_muted
            } else if active {
                palette.toolbar_active_fg
            } else {
                palette.toolbar_icon
            };
            let label_color = if disabled {
                palette.toolbar_icon_muted
            } else if active {
                palette.toolbar_active_fg
            } else {
                palette.toolbar_label
            };

            let icon_size = 18.0;
            let icon_x = ((width - icon_size) / 2.0).round();
            p.icon(
                icon,
                Rect::new(icon_x, 5.0, icon_size, icon_size),
                icon_color,
            );

            let font = if active {
                Font::ui(11.0).weight(FontWeight::MEDIUM)
            } else {
                Font::ui(11.0)
            };
            let text_w = p.measure(font, label);
            let text_x = ((width - text_w) / 2.0).max(2.0);
            p.text(font, (text_x, 28.0), label, label_color);
        });

    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    resp
}

/// Top toolbar button featuring a crisp top icon and centered 11px micro-label underneath.
#[allow(clippy::too_many_arguments)]
pub fn toolbar_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    icon: IconName,
    label: &str,
    width: f32,
    active: bool,
    disabled: bool,
    tooltip: &str,
) -> bool {
    let resp = toolbar_button_response(ui, palette, icon, label, width, active, disabled, tooltip);
    canvas_activated(ui, &resp, disabled)
}

/// Top toolbar Quick Entry (`快速入口`) button matching the reference box-with-plus icon.
pub fn toolbar_quick_entry_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    active: bool,
    tooltip: &str,
) -> bool {
    const WIDTH: f32 = 58.0;
    const HEIGHT: f32 = 44.0;
    const LABEL: &str = "快速入口";

    let resp = focusable_button_canvas(ui, WIDTH, HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(LABEL)
        .rounded(6)
        .paint(|p| {
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            let bg: Option<Color> = if active {
                Some(if pressed {
                    palette
                        .toolbar_active_bg
                        .mix(palette.toolbar_active_fg, 0.16)
                } else if hovered {
                    palette
                        .toolbar_active_bg
                        .mix(palette.toolbar_active_fg, 0.08)
                } else {
                    palette.toolbar_active_bg
                })
            } else if pressed {
                Some(palette.toolbar_pressed)
            } else if hovered {
                Some(palette.toolbar_hover)
            } else {
                None
            };
            if let Some(fill) = bg {
                p.rounded(Rect::new(0.0, 0.0, WIDTH, HEIGHT), 6.0, fill);
            }

            // Crisp rounded box + inner plus sign matching OmniFocus Quick Entry icon.
            let c = if active {
                palette.toolbar_active_fg
            } else {
                palette.toolbar_icon
            };
            let cx = WIDTH / 2.0;
            let top = 6.0;
            let box_w = 16.0;
            let box_h = 15.0;
            let bx = cx - box_w / 2.0;
            p.rounded(Rect::new(bx, top, box_w, box_h), 3.5, c);
            let inner_bg = bg.unwrap_or(palette.toolbar_bg);
            p.rounded(
                Rect::new(bx + 1.6, top + 1.6, box_w - 3.2, box_h - 3.2),
                2.2,
                inner_bg,
            );
            // Inner plus
            let mid_y = top + box_h / 2.0;
            p.line((cx - 3.5, mid_y), (cx + 3.5, mid_y), 1.5, c);
            p.line((cx, mid_y - 3.5), (cx, mid_y + 3.5), 1.5, c);

            let font = if active {
                Font::ui(11.0).weight(FontWeight::MEDIUM)
            } else {
                Font::ui(11.0)
            };
            let label_color = if active {
                palette.toolbar_active_fg
            } else {
                palette.toolbar_label
            };
            let text_w = p.measure(font, LABEL);
            let text_x = ((WIDTH - text_w) / 2.0).max(2.0);
            p.text(font, (text_x, 28.0), LABEL, label_color);
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, false)
}

/// Top toolbar composite `< >` Back / Forward navigation cluster with shared micro-label below.
///
/// Returns `(back_clicked, forward_clicked)`.
pub fn toolbar_history_control(
    ui: &mut Ui<'_>,
    palette: &Palette,
    can_back: bool,
    can_forward: bool,
) -> (bool, bool) {
    ui.column()
        .h(44)
        .items_center()
        .justify_start()
        .pt(2)
        .gap(2)
        .children(|ui| {
            let (back, forward) = ui.row().gap(2).items_center().children(|ui| {
                let back = history_arrow_button(
                    ui,
                    palette,
                    IconName::ChevronLeft,
                    "后退",
                    "后退到上一个视图 (Alt+Left)",
                    can_back,
                );
                let forward = history_arrow_button(
                    ui,
                    palette,
                    IconName::ChevronRight,
                    "前进",
                    "前进到下一个视图 (Alt+Right)",
                    can_forward,
                );
                (back, forward)
            });
            ui.text("后退 / 前进")
                .text_size(11)
                .text_color(palette.toolbar_label);
            (back, forward)
        })
}

fn history_arrow_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    icon: IconName,
    label: &str,
    tooltip: &str,
    enabled: bool,
) -> bool {
    const W: f32 = 30.0;
    const H: f32 = 22.0;
    let resp = focusable_button_canvas(ui, W, H, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(label)
        .rounded(5)
        .paint(|p| {
            let hovered = enabled && p.response().hovered();
            let pressed = enabled && p.response().pressed();
            let bg: Option<Color> = if pressed {
                Some(palette.toolbar_pressed)
            } else if hovered {
                Some(palette.toolbar_hover)
            } else {
                None
            };
            if let Some(fill) = bg {
                p.rounded(Rect::new(0.0, 0.0, W, H), 5.0, fill);
            }
            let color = if enabled {
                palette.toolbar_icon
            } else {
                palette.toolbar_icon_muted
            };
            p.icon(icon, Rect::new(7.0, 3.0, 16.0, 16.0), color);
        });
    if enabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, !enabled)
}

/// Narrow vertical colored icon rail item with top-right capsule count badge, centered label,
/// and optional drag-drop container highlight (`F-13`).
pub fn rail_nav_item_with_drop_highlight(
    ui: &mut Ui<'_>,
    palette: &Palette,
    view: BuiltInView,
    count: u64,
    selected: bool,
    drop_highlighted: bool,
    tooltip: &str,
) -> Response {
    const ITEM_W: f32 = ICON_RAIL_WIDTH;
    const ITEM_H: f32 = 60.0;

    let accent = view.accent_color(palette.is_dark);
    let label = view.label();
    let count_text = if count > 99 {
        "99+".to_string()
    } else {
        count.to_string()
    };
    let drop_hl = crate::drag_drop::drop_container_highlight_colors(palette.is_dark);

    // Only claim Space/Enter on the rail item itself; bare Up/Down/Home/End navigation is
    // handled directly in `render_icon_rail` with an explicit modifier check so chords such as
    // `Ctrl+Up/Down` (outline navigation) and `Ctrl+Shift+Up/Down` (task reordering) pass
    // straight through CPUI's keymap even while a rail icon holds focus.
    let resp = focusable_button_canvas(ui, ITEM_W, ITEM_H, &[Key::Space, Key::Enter])
        .aria_role(Role::Link)
        .aria_label(label)
        .aria_value(&count_text)
        .rounded(8)
        .paint(|p| {
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();

            if drop_highlighted {
                p.rounded(
                    Rect::new(4.0, 2.0, ITEM_W - 8.0, ITEM_H - 4.0),
                    9.0,
                    drop_hl.border,
                );
                p.rounded(
                    Rect::new(5.5, 3.5, ITEM_W - 11.0, ITEM_H - 7.0),
                    7.5,
                    palette
                        .rail_bg
                        .mix(drop_hl.accent, if palette.is_dark { 0.24 } else { 0.14 }),
                );
            } else if selected {
                p.rounded(
                    Rect::new(6.0, 3.0, ITEM_W - 14.0, ITEM_H - 6.0),
                    8.0,
                    palette.rail_active_bg,
                );
                // Signature OmniFocus right-edge vertical indicator bar on active perspective.
                p.rounded(
                    Rect::new(ITEM_W - 4.5, 9.0, 3.5, ITEM_H - 18.0),
                    1.75,
                    accent,
                );
            } else if pressed {
                p.rounded(
                    Rect::new(6.0, 3.0, ITEM_W - 14.0, ITEM_H - 6.0),
                    8.0,
                    palette.rail_active_bg,
                );
            } else if hovered {
                p.rounded(
                    Rect::new(6.0, 3.0, ITEM_W - 14.0, ITEM_H - 6.0),
                    8.0,
                    palette.rail_hover,
                );
            }

            let icon_size = 22.0;
            let icon_x = ((ITEM_W - icon_size) / 2.0).round();
            let icon_y = 10.0;
            p.icon(
                view.icon(),
                Rect::new(icon_x, icon_y, icon_size, icon_size),
                accent,
            );

            // Top-right overlapping capsule count bubble whenever count > 0.
            if count > 0 {
                let badge_font = Font::ui(10.0).bold();
                let num_w = p.measure(badge_font, &count_text);
                let pill_h = 16.0;
                let pill_w = (num_w + 9.0).max(pill_h);
                let pill_x = (icon_x + 14.0).min(ITEM_W - pill_w - 7.0);
                let pill_y = 4.0;

                // Subtle halo separates the capsule cleanly from the underlying icon stroke.
                let halo = if selected {
                    palette.rail_active_bg
                } else {
                    palette.rail_bg
                };
                p.rounded(
                    Rect::new(pill_x - 1.5, pill_y - 1.5, pill_w + 3.0, pill_h + 3.0),
                    (pill_h + 3.0) / 2.0,
                    halo,
                );
                let pill_color = if selected {
                    accent.mix(palette.rail_badge_bg, 0.35)
                } else {
                    palette.rail_badge_bg
                };
                p.rounded(
                    Rect::new(pill_x, pill_y, pill_w, pill_h),
                    pill_h / 2.0,
                    pill_color,
                );
                let tx = pill_x + (pill_w - num_w) / 2.0;
                p.text(
                    badge_font,
                    (tx, pill_y + 2.8),
                    &count_text,
                    palette.rail_badge_fg,
                );
            }

            let label_font = if selected {
                Font::ui(11.0).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(11.0)
            };
            let label_color = if selected {
                palette.rail_label_active
            } else {
                palette.rail_label
            };
            let label_w = p.measure(label_font, label);
            let label_x = ((ITEM_W - label_w) / 2.0).max(2.0);
            p.text(label_font, (label_x, 38.0), label, label_color);
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    resp
}

/// Clickable completion circle (`○` active / solid check completed / minus dropped) on task rows.
pub fn completion_circle_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    task: &Task,
    effective_flagged: bool,
    urgency: TaskUrgency,
) -> bool {
    completion_circle_button_with_response(ui, palette, task, effective_flagged, urgency).0
}

/// Same as [`completion_circle_button`], also returning the underlying [`Response`] so drag-drop
/// hit exclusion can avoid intercepting completion-circle clicks.
pub fn completion_circle_button_with_response(
    ui: &mut Ui<'_>,
    palette: &Palette,
    task: &Task,
    effective_flagged: bool,
    urgency: TaskUrgency,
) -> (bool, Response) {
    const SIZE: f32 = 22.0;
    let status = task.lifecycle_status();
    let status_text = match status {
        TaskLifecycleStatus::Active => "活跃",
        TaskLifecycleStatus::Completed => "已完成",
        TaskLifecycleStatus::Dropped => "已放弃",
    };

    let resp = focusable_button_canvas(ui, SIZE, SIZE, &[Key::Space, Key::Enter])
        .aria_role(Role::CheckBox)
        .aria_label(format!("完成状态：{}", task.title))
        .aria_value(status_text)
        .rounded(11)
        .paint(|p| {
            let hovered = p.response().hovered();
            let center = (SIZE / 2.0, SIZE / 2.0);
            match status {
                TaskLifecycleStatus::Completed => {
                    let fill = if hovered {
                        palette
                            .circle_done_fill
                            .mix(palette.circle_done_check, 0.14)
                    } else {
                        palette.circle_done_fill
                    };
                    p.rounded(Rect::new(3.0, 3.0, 16.0, 16.0), 8.0, fill);
                    p.icon(
                        IconName::Check,
                        Rect::new(6.0, 6.0, 10.0, 10.0),
                        palette.circle_done_check,
                    );
                }
                TaskLifecycleStatus::Dropped => {
                    p.rounded(
                        Rect::new(3.0, 3.0, 16.0, 16.0),
                        8.0,
                        palette.text_muted.alpha(0.32),
                    );
                    p.icon(
                        IconName::Minus,
                        Rect::new(6.0, 6.0, 10.0, 10.0),
                        palette.text_secondary,
                    );
                }
                TaskLifecycleStatus::Active => {
                    if hovered {
                        p.rounded(
                            Rect::new(3.0, 3.0, 16.0, 16.0),
                            8.0,
                            palette.circle_hover_fill,
                        );
                    }
                    let ring_color = match urgency {
                        TaskUrgency::Overdue => palette.overdue,
                        TaskUrgency::DueSoon => palette.due_soon,
                        TaskUrgency::None => {
                            if effective_flagged {
                                palette.flag_active
                            } else if hovered {
                                palette.toolbar_active_fg
                            } else {
                                palette.circle_stroke
                            }
                        }
                    };
                    p.circle(center, 7.5, 1.6, ring_color);
                }
            }
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    let tip = match status {
        TaskLifecycleStatus::Completed => "点击恢复为未完成",
        TaskLifecycleStatus::Dropped => "点击恢复为活跃任务",
        TaskLifecycleStatus::Active => "点击标记为已完成",
    };
    ui.tooltip(&resp, tip);
    (canvas_activated(ui, &resp, false), resp)
}

/// Draws a crisp OmniFocus-style solid filled flag inside `rect`.
pub(crate) fn paint_solid_flag(p: &mut Painter<'_>, rect: Rect, color: Color) {
    let pole_x = rect.x + rect.w * 0.24;
    let pole_top = rect.y + rect.h * 0.14;
    let pole_bottom = rect.y + rect.h * 0.88;
    let stroke = (rect.w * 0.11).clamp(1.2, 2.0);
    p.line((pole_x, pole_top), (pole_x, pole_bottom), stroke, color);

    let flag_w = rect.w * 0.56;
    let flag_h = rect.h * 0.44;
    p.rounded(
        Rect::new(pole_x, pole_top, flag_w, flag_h),
        (rect.w * 0.1).clamp(1.2, 2.2),
        color,
    );
}

/// Clickable flag icon button on the right edge of each task row.
///
/// Clearly distinguishes:
/// - **Own flag** (`task.flagged == true`): bold solid filled orange flag (click to remove).
/// - **Inherited flag** (`!task.flagged && effective.inherited_flagged`): soft light-orange
///   outline-only flag with subtle tinted frame (click to promote to own flag).
/// - **Unflagged**: muted outline flag.
pub fn flag_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    task: &Task,
    effective: &EffectiveTaskAttributes,
) -> bool {
    flag_button_with_response(ui, palette, task, effective).0
}

/// Same as [`flag_button`], also returning the underlying [`Response`] so drag-drop hit exclusion
/// can avoid intercepting flag button clicks.
pub fn flag_button_with_response(
    ui: &mut Ui<'_>,
    palette: &Palette,
    task: &Task,
    effective: &EffectiveTaskAttributes,
) -> (bool, Response) {
    const SIZE: f32 = 24.0;
    let value_label = if task.flagged {
        "自身旗标"
    } else if effective.inherited_flagged {
        match effective.flag_inheritance_source {
            Some(InheritanceSource::ParentTask) => "继承自父任务",
            Some(InheritanceSource::Project) | None => "继承自项目",
        }
    } else {
        "未标注"
    };

    let resp = focusable_button_canvas(ui, SIZE, SIZE, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(format!("切换旗标：{}", task.title))
        .aria_value(value_label)
        .rounded(6)
        .paint(|p| {
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            if pressed {
                p.rounded(
                    Rect::new(0.0, 0.0, SIZE, SIZE),
                    6.0,
                    palette.flag_active.alpha(0.22),
                );
            } else if hovered {
                p.rounded(
                    Rect::new(0.0, 0.0, SIZE, SIZE),
                    6.0,
                    palette.flag_active.alpha(0.12),
                );
            } else if !task.flagged && effective.inherited_flagged {
                p.rounded(
                    Rect::new(1.0, 1.0, SIZE - 2.0, SIZE - 2.0),
                    6.0,
                    palette.flag_inherited_bg,
                );
            }

            if task.flagged {
                paint_solid_flag(p, Rect::new(3.5, 3.5, 17.0, 17.0), palette.flag_active);
            } else if effective.inherited_flagged {
                let color = if hovered {
                    palette.flag_active
                } else {
                    palette.flag_inherited
                };
                p.icon(IconName::Flag, Rect::new(4.5, 4.5, 15.0, 15.0), color);
            } else {
                let color = if hovered {
                    palette.flag_active
                } else {
                    palette.flag_inactive
                };
                p.icon(IconName::Flag, Rect::new(4.5, 4.5, 15.0, 15.0), color);
            }
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    let tip = if task.flagged {
        "任务自身旗标 · 点击取消旗标"
    } else if effective.inherited_flagged {
        match effective.flag_inheritance_source {
            Some(InheritanceSource::ParentTask) => "继承自父任务旗标 · 点击为任务自身添加实心旗标",
            Some(InheritanceSource::Project) | None => {
                "继承自所属项目旗标 · 点击为任务自身添加实心旗标"
            }
        }
    } else {
        "添加旗标"
    };
    ui.tooltip(&resp, tip);
    (canvas_activated(ui, &resp, false), resp)
}

/// Compact light-orange pill badge rendered on task rows whose flag is inherited from a parent
/// task or owning project rather than set directly on the task itself.
pub fn inherited_flag_chip(
    ui: &mut Ui<'_>,
    palette: &Palette,
    selected: bool,
    source: Option<InheritanceSource>,
) -> bool {
    let label = match source {
        Some(InheritanceSource::ParentTask) => "继承自父任务",
        Some(InheritanceSource::Project) | None => "继承自项目",
    };
    let bg = if selected {
        palette.flag_active.alpha(0.16)
    } else {
        palette.flag_inherited_bg
    };
    let resp = ui
        .row()
        .px(6)
        .py(1)
        .gap(3)
        .items_center()
        .bg(bg)
        .border(1, palette.flag_inherited_border)
        .rounded(999)
        .children_with_response(|ui| {
            ui.text(label)
                .text_size(10)
                .font_medium()
                .text_color(palette.flag_active);
        })
        .1;
    resp.clicked()
}

/// Clickable solid/outline flag button for toggling a project's own flag.
pub fn project_flag_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    flagged: bool,
    project_title: &str,
    aria_label: &str,
) -> bool {
    const SIZE: f32 = 24.0;
    let resp = focusable_button_canvas(ui, SIZE, SIZE, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if flagged { "已标注" } else { "未标注" })
        .rounded(6)
        .paint(|p| {
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            if pressed {
                p.rounded(
                    Rect::new(0.0, 0.0, SIZE, SIZE),
                    6.0,
                    palette.flag_active.alpha(0.22),
                );
            } else if hovered {
                p.rounded(
                    Rect::new(0.0, 0.0, SIZE, SIZE),
                    6.0,
                    palette.flag_active.alpha(0.12),
                );
            }
            if flagged {
                paint_solid_flag(p, Rect::new(3.5, 3.5, 17.0, 17.0), palette.flag_active);
            } else {
                let color = if hovered {
                    palette.flag_active
                } else {
                    palette.flag_inactive
                };
                p.icon(IconName::Flag, Rect::new(4.5, 4.5, 15.0, 15.0), color);
            }
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    let tip = if flagged {
        format!("取消项目「{project_title}」旗标")
    } else {
        format!("为项目「{project_title}」添加旗标（子任务将自动继承）")
    };
    ui.tooltip(&resp, &tip);
    canvas_activated(ui, &resp, false)
}

/// Small solid orange flag badge rendered inline on flagged project rows in the outline sidebar.
pub fn mini_solid_flag_indicator(ui: &mut Ui<'_>, palette: &Palette) -> bool {
    let resp = ui.canvas(14, 14).paint(|p| {
        paint_solid_flag(p, Rect::new(0.5, 0.5, 13.0, 13.0), palette.flag_active);
    });
    resp.clicked()
}

/// Compact 24×24 icon button used in secondary outline headers and selection action bars.
#[allow(clippy::too_many_arguments)]
pub fn outline_icon_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    icon: IconName,
    label: &str,
    tooltip: &str,
    active: bool,
    disabled: bool,
    danger: bool,
) -> bool {
    const SIZE: f32 = 24.0;
    let resp = focusable_button_canvas(ui, SIZE, SIZE, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(label)
        .rounded(5)
        .paint(|p| {
            let hovered = !disabled && p.response().hovered();
            let pressed = !disabled && p.response().pressed();
            let bg: Option<Color> = if active {
                Some(palette.toolbar_active_bg)
            } else if pressed {
                Some(if danger {
                    palette.overdue.alpha(0.2)
                } else {
                    palette.toolbar_pressed
                })
            } else if hovered {
                Some(if danger {
                    palette.overdue.alpha(0.12)
                } else {
                    palette.outline_hover
                })
            } else {
                None
            };
            if let Some(fill) = bg {
                p.rounded(Rect::new(0.0, 0.0, SIZE, SIZE), 5.0, fill);
            }
            let color = if disabled {
                palette.toolbar_icon_muted
            } else if active {
                palette.toolbar_active_fg
            } else if danger && (hovered || pressed) {
                palette.overdue
            } else {
                palette.toolbar_icon
            };
            p.icon(icon, Rect::new(5.0, 5.0, 14.0, 14.0), color);
        });
    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, disabled)
}

/// Compact 18×18 expand/collapse chevron toggle for folder and parent-tag rows in outline trees.
pub fn chevron_toggle_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    collapsed: bool,
    label: &str,
) -> bool {
    chevron_toggle_button_with_response(ui, palette, collapsed, label).0
}

/// Same as [`chevron_toggle_button`], also returning its [`Response`] for drag-drop exclusion.
pub fn chevron_toggle_button_with_response(
    ui: &mut Ui<'_>,
    palette: &Palette,
    collapsed: bool,
    label: &str,
) -> (bool, Response) {
    const SIZE: f32 = 18.0;
    let resp = focusable_button_canvas(ui, SIZE, SIZE, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(label)
        .aria_value(if collapsed { "已折叠" } else { "已展开" })
        .rounded(4)
        .paint(|p| {
            if p.response().hovered() {
                p.rounded(Rect::new(0.0, 0.0, SIZE, SIZE), 4.0, palette.outline_hover);
            }
            let icon = if collapsed {
                IconName::ChevronRight
            } else {
                IconName::ChevronDown
            };
            p.icon(icon, Rect::new(3.0, 3.0, 12.0, 12.0), palette.text_muted);
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    (canvas_activated(ui, &resp, false), resp)
}

/// Compact ghost icon action button used in the stage header for selected task actions
/// (move up, move down, soft delete).
pub fn stage_action_icon_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    icon: IconName,
    label: &str,
    tooltip: &str,
    disabled: bool,
    danger: bool,
) -> bool {
    const SIZE: f32 = 28.0;
    let resp = focusable_button_canvas(ui, SIZE, SIZE, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(label)
        .rounded(6)
        .paint(|p| {
            let hovered = !disabled && p.response().hovered();
            let pressed = !disabled && p.response().pressed();
            let bg: Option<Color> = if pressed {
                Some(if danger {
                    palette.overdue.alpha(0.2)
                } else {
                    palette.toolbar_pressed
                })
            } else if hovered {
                Some(if danger {
                    palette.overdue.alpha(0.12)
                } else {
                    palette.toolbar_hover
                })
            } else {
                None
            };
            if let Some(fill) = bg {
                p.rounded(Rect::new(0.0, 0.0, SIZE, SIZE), 6.0, fill);
            }
            let color = if disabled {
                palette.toolbar_icon_muted
            } else if danger && (hovered || pressed) {
                palette.overdue
            } else {
                palette.toolbar_icon
            };
            p.icon(icon, Rect::new(6.0, 6.0, 16.0, 16.0), color);
        });
    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, disabled)
}

/// Small note indicator icon rendered to the left of the flag button on task rows.
/// Returns `true` if clicked so enclosing card selection handles clicks seamlessly.
pub fn note_indicator_icon(
    ui: &mut Ui<'_>,
    palette: &Palette,
    has_note: bool,
    selected: bool,
) -> bool {
    const SIZE: f32 = 20.0;
    let color = if has_note {
        if selected {
            palette.selected_meta_fg
        } else {
            palette.text_secondary
        }
    } else {
        palette.selected_placeholder_fg
    };
    let resp = ui.canvas(SIZE, SIZE).paint(|p| {
        p.icon(IconName::FileText, Rect::new(3.0, 3.0, 14.0, 14.0), color);
    });
    if has_note {
        ui.tooltip(&resp, "包含备注");
    }
    resp.clicked()
}

/// Compact inline icon + label pair for selected task metadata (project, tags, schedule).
/// Returns `true` if either the icon or label was clicked.
pub fn meta_inline_item(
    ui: &mut Ui<'_>,
    icon: IconName,
    text: &str,
    color: Color,
    bold: bool,
) -> bool {
    let (icon_clicked, row_resp) = ui.row().gap(4).items_center().children_with_response(|ui| {
        let icon_resp = ui.canvas(13, 13).paint(|p| {
            p.icon(icon, Rect::new(0.5, 0.5, 12.0, 12.0), color);
        });
        ui.text(text)
            .text_size(12)
            .text_color(color)
            .when(bold, |t| t.font_semibold())
            .truncate();
        icon_resp.clicked()
    });
    icon_clicked || row_resp.clicked()
}

/// Warm amber capsule pill used to highlight `DueSoon` (within 2 days) due dates on task rows
/// and selected blue cards with high contrast in both Light and Dark themes.
pub fn due_soon_schedule_chip(
    ui: &mut Ui<'_>,
    palette: &Palette,
    date_text: &str,
    selected: bool,
    show_icon: bool,
) -> bool {
    let bg = if selected {
        palette.due_soon_selected_bg
    } else {
        palette.due_soon_bg
    };
    let (icon_clicked, row_resp) = ui
        .row()
        .px(6)
        .py(1)
        .gap(4)
        .items_center()
        .bg(bg)
        .border(1, palette.due_soon_border)
        .rounded(999)
        .children_with_response(|ui| {
            let icon_clicked = if show_icon {
                ui.canvas(12, 12)
                    .paint(|p| {
                        p.icon(
                            IconName::Calendar,
                            Rect::new(0.0, 0.0, 12.0, 12.0),
                            palette.due_soon,
                        );
                    })
                    .clicked()
            } else {
                false
            };
            ui.text("即将到期")
                .text_size(11)
                .font_semibold()
                .text_color(palette.due_soon);
            ui.text(date_text)
                .text_size(11)
                .font_semibold()
                .text_color(palette.due_soon);
            icon_clicked
        });
    ui.tooltip(&row_resp, "即将到期（未来 2 天内截止）");
    icon_clicked || row_resp.clicked()
}

/// Interactive inline icon + label pair on a selected task card that reveals a pointer cursor
/// on hover and opens the corresponding inspector section when clicked anywhere on the chip.
pub fn clickable_meta_inline_item(
    ui: &mut Ui<'_>,
    palette: &Palette,
    icon: IconName,
    text: &str,
    color: Color,
    bold: bool,
    tooltip: &str,
) -> bool {
    let (icon_clicked, row_resp) = ui
        .row()
        .px(4)
        .py(1)
        .gap(4)
        .items_center()
        .rounded(4)
        .hover(|s| s.bg(palette.toolbar_active_fg.alpha(0.12)))
        .children_with_response(|ui| {
            let icon_resp = ui.canvas(13, 13).paint(|p| {
                p.icon(icon, Rect::new(0.5, 0.5, 12.0, 12.0), color);
            });
            ui.text(text)
                .text_size(12)
                .text_color(color)
                .when(bold, |t| t.font_semibold())
                .truncate();
            icon_resp.clicked()
        });
    if row_resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&row_resp, tooltip);
    icon_clicked || row_resp.clicked()
}
