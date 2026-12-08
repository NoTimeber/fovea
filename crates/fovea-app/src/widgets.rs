//! Custom OmniFocus 4-styled immediate-mode widgets built on CPUI's `Canvas` and `Painter`.

use std::hash::Hash;

use cpui::accesskit::Role;
use cpui::{
    Canvas, Color, CursorIcon, Font, FontWeight, IconName, Key, Painter, Rect, Response, Sizing, Ui,
};
use fovea_core::{
    EffectiveTaskAttributes, InheritanceSource, Task, TaskItemView, TaskLifecycleStatus,
    TaskUrgency,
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
        .aria_value(if active { "已开启" } else { "已关闭" })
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

/// Semantic alias matching `OPT-09` terminology for task lifecycle status.
pub type TaskStatus = TaskLifecycleStatus;

/// Semantic alias matching `OPT-09` terminology for due-date urgency.
pub type DueUrgency = TaskUrgency;

/// Fixed logical square size (`22×22`) of the unified task status circle button.
pub const STATUS_CIRCLE_SIZE: f32 = 22.0;

/// Unified visual specification for Fovea's OmniFocus 4-styled task status circle (`OPT-09`).
///
/// Consumed by all task-list views (main stage, Forecast, Custom Perspectives, Review, and Search)
/// so repeating dots (`•••`), dual urgency+flagged semantics, action-group container rings, and
/// closed states stay 100% consistent across the entire application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusCircleSpec {
    pub status: TaskStatus,
    pub urgency: DueUrgency,
    pub effective_flagged: bool,
    pub is_repeating: bool,
    pub is_action_group: bool,
}

impl StatusCircleSpec {
    /// Constructs a [`StatusCircleSpec`] directly from all semantic flags.
    pub const fn new(
        status: TaskStatus,
        urgency: DueUrgency,
        effective_flagged: bool,
        is_repeating: bool,
        is_action_group: bool,
    ) -> Self {
        Self {
            status,
            urgency,
            effective_flagged,
            is_repeating,
            is_action_group,
        }
    }

    /// Builds a [`StatusCircleSpec`] from a core [`Task`] plus resolved flag/urgency/group flags.
    pub fn from_task(
        task: &Task,
        effective_flagged: bool,
        urgency: DueUrgency,
        is_action_group: bool,
    ) -> Self {
        Self {
            status: task.lifecycle_status(),
            urgency,
            effective_flagged,
            is_repeating: task.repeat_rule.is_some(),
            is_action_group,
        }
    }

    /// Builds a [`StatusCircleSpec`] directly from a hydrated [`TaskItemView`] and `urgency`.
    #[allow(dead_code)]
    pub fn from_task_item(item: &TaskItemView, urgency: DueUrgency) -> Self {
        Self::from_task(
            &item.task,
            item.effective.effective_flagged,
            urgency,
            item.subtask_count > 0,
        )
    }

    /// Returns `true` when an active task carries both deadline urgency (`Overdue` / `DueSoon`)
    /// and an active flag (`effective_flagged == true`), requiring the dual-state overlay badge.
    pub const fn is_dual_urgency_flagged(self) -> bool {
        matches!(self.status, TaskLifecycleStatus::Active)
            && matches!(self.urgency, TaskUrgency::Overdue | TaskUrgency::DueSoon)
            && self.effective_flagged
    }

    /// Builds the Simplified Chinese AccessKit `aria_value` summarizing active semantic modifiers.
    pub fn aria_value(self) -> String {
        match self.status {
            TaskLifecycleStatus::Completed => "已完成".to_string(),
            TaskLifecycleStatus::Dropped => "已放弃".to_string(),
            TaskLifecycleStatus::Active => {
                let mut parts: Vec<&'static str> = Vec::with_capacity(5);
                parts.push("活跃");
                match self.urgency {
                    TaskUrgency::Overdue => parts.push("逾期"),
                    TaskUrgency::DueSoon => parts.push("即将到期"),
                    TaskUrgency::None => {}
                }
                if self.effective_flagged {
                    parts.push("已标注");
                }
                if self.is_repeating {
                    parts.push("重复任务");
                }
                if self.is_action_group {
                    parts.push("行动组");
                }
                parts.join(" · ")
            }
        }
    }

    /// Returns the hover tooltip text describing the circle's semantic click action.
    pub const fn tooltip(self) -> &'static str {
        match self.status {
            TaskLifecycleStatus::Completed => "点击恢复为未完成",
            TaskLifecycleStatus::Dropped => "点击恢复为活跃任务",
            TaskLifecycleStatus::Active => {
                if self.is_repeating {
                    "重复任务 · 点击完成并生成下一次实例"
                } else if self.is_action_group {
                    "行动组 · 点击标记为已完成"
                } else {
                    "点击标记为已完成"
                }
            }
        }
    }
}

/// Geometry and ink for the subtle inner concentric ring rendered on Action Group status circles.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InnerRingVisual {
    pub radius: f32,
    pub stroke_width: f32,
    pub color: Color,
}

/// Geometry and ink for the upper-right 45° flag corner badge on dual urgency+flagged circles.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DualFlagBadgeVisual {
    pub center: (f32, f32),
    pub dot_radius: f32,
    pub halo_radius: f32,
    pub halo_color: Color,
    pub dot_color: Color,
}

/// Geometry and ink for the three centered horizontal repeat dots (`•••`) inside repeating circles.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RepeatDotsVisual {
    pub centers: [(f32, f32); 3],
    pub radius: f32,
    pub color: Color,
}

/// Resolved paint parameters for an active [`StatusCircleSpec`], exposed for deterministic
/// unit verification across Light and Dark palettes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StatusCircleVisual {
    pub ring_color: Color,
    pub outer_stroke_width: f32,
    /// Optional subtle inner concentric ring for action groups.
    pub inner_action_group_ring: Option<InnerRingVisual>,
    /// Optional soft warm inner wash when `(Overdue || DueSoon) && effective_flagged`.
    pub dual_flag_tint_fill: Option<Color>,
    /// Optional upper-right 45° flag corner badge.
    pub dual_flag_badge: Option<DualFlagBadgeVisual>,
    /// Optional three centered horizontal repeat dots (`•••`).
    pub repeat_dots: Option<RepeatDotsVisual>,
}

/// Resolves exact stroke colors, double-ring container geometry, dual urgency+flagged badge
/// overlay, and repeating `•••` dot geometry for an active [`StatusCircleSpec`].
pub fn resolve_status_circle_visual(
    spec: StatusCircleSpec,
    palette: &Palette,
    hovered: bool,
) -> StatusCircleVisual {
    let center = (STATUS_CIRCLE_SIZE / 2.0, STATUS_CIRCLE_SIZE / 2.0);
    let ring_color = match spec.urgency {
        TaskUrgency::Overdue => palette.overdue,
        TaskUrgency::DueSoon => palette.due_soon,
        TaskUrgency::None => {
            if spec.effective_flagged {
                palette.flag_active
            } else if hovered {
                palette.toolbar_active_fg
            } else {
                palette.circle_stroke
            }
        }
    };

    let outer_stroke_width = if spec.is_action_group { 1.9 } else { 1.6 };

    let inner_action_group_ring = if spec.is_action_group {
        let (radius, stroke_width) = if spec.is_repeating {
            (5.45, 0.9)
        } else {
            (5.0, 1.0)
        };
        let alpha = if palette.is_dark { 0.44 } else { 0.34 };
        Some(InnerRingVisual {
            radius,
            stroke_width,
            color: ring_color.alpha(alpha),
        })
    } else {
        None
    };

    let (dual_flag_tint_fill, dual_flag_badge) = if spec.is_dual_urgency_flagged() {
        let wash = palette
            .flag_active
            .alpha(if palette.is_dark { 0.16 } else { 0.11 });
        // Placed on the upper-right 45° quadrant of the 7.5px outer ring so urgency ring color and
        // orange flag badge stay simultaneously legible without crowding inner repeat dots.
        let badge = DualFlagBadgeVisual {
            center: (center.0 + 5.6, center.1 - 5.6),
            dot_radius: 2.45,
            halo_radius: 3.35,
            halo_color: palette.stage_bg,
            dot_color: palette.flag_active,
        };
        (Some(wash), Some(badge))
    } else {
        (None, None)
    };

    let repeat_dots = if spec.is_repeating {
        Some(RepeatDotsVisual {
            centers: [
                (center.0 - 3.2, center.1),
                (center.0, center.1),
                (center.0 + 3.2, center.1),
            ],
            radius: 1.2,
            color: ring_color,
        })
    } else {
        None
    };

    StatusCircleVisual {
        ring_color,
        outer_stroke_width,
        inner_action_group_ring,
        dual_flag_tint_fill,
        dual_flag_badge,
        repeat_dots,
    }
}

/// Unified OmniFocus 4-styled completion circle button (`OPT-09`) supporting:
/// - Repeating tasks (`Active && is_repeating`): three horizontal micro-dots (`•••`) inside the circle.
/// - Dual urgency + flag (`(Overdue | DueSoon) && effective_flagged`): red/amber urgency ring
///   paired with a crisp orange upper-right 45° corner badge + subtle inner wash.
/// - Action group containers (`Active && is_action_group`): slightly bolder outer ring + refined
///   concentric inner ring.
/// - `Completed` (solid accent fill + check) and `Dropped` (soft muted circle + minus).
pub fn completion_circle_button_with_spec(
    ui: &mut Ui<'_>,
    id: impl Hash,
    aria_title: &str,
    spec: StatusCircleSpec,
    palette: &Palette,
) -> (bool, Response) {
    let aria_val = spec.aria_value();
    let tip = spec.tooltip();

    ui.key(("status_circle", id), |ui| {
        let resp = focusable_button_canvas(
            ui,
            STATUS_CIRCLE_SIZE,
            STATUS_CIRCLE_SIZE,
            &[Key::Space, Key::Enter],
        )
        .aria_role(Role::CheckBox)
        .aria_label(format!("完成状态：{aria_title}"))
        .aria_value(&aria_val)
        .rounded(11)
        .paint(|p| {
            let hovered = p.response().hovered();
            let center = (STATUS_CIRCLE_SIZE / 2.0, STATUS_CIRCLE_SIZE / 2.0);
            match spec.status {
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
                        palette
                            .text_muted
                            .alpha(if palette.is_dark { 0.36 } else { 0.30 }),
                    );
                    p.circle(center, 7.5, 1.1, palette.text_muted.alpha(0.55));
                    p.icon(
                        IconName::Minus,
                        Rect::new(6.0, 6.0, 10.0, 10.0),
                        palette.text_secondary,
                    );
                }
                TaskLifecycleStatus::Active => {
                    let visual = resolve_status_circle_visual(spec, palette, hovered);
                    if let Some(wash) = visual.dual_flag_tint_fill {
                        p.rounded(Rect::new(4.0, 4.0, 14.0, 14.0), 7.0, wash);
                    }
                    if hovered {
                        p.rounded(
                            Rect::new(3.0, 3.0, 16.0, 16.0),
                            8.0,
                            palette.circle_hover_fill,
                        );
                    }
                    if let Some(inner) = visual.inner_action_group_ring {
                        p.circle(center, inner.radius, inner.stroke_width, inner.color);
                    }
                    p.circle(center, 7.5, visual.outer_stroke_width, visual.ring_color);

                    if let Some(dots) = visual.repeat_dots {
                        let dot_r = dots.radius;
                        for (cx, cy) in dots.centers {
                            p.rounded(
                                Rect::new(cx - dot_r, cy - dot_r, dot_r * 2.0, dot_r * 2.0),
                                dot_r,
                                dots.color,
                            );
                        }
                    }

                    if let Some(badge) = visual.dual_flag_badge {
                        let (bx, by) = badge.center;
                        let halo_r = badge.halo_radius;
                        let dot_r = badge.dot_radius;
                        p.rounded(
                            Rect::new(bx - halo_r, by - halo_r, halo_r * 2.0, halo_r * 2.0),
                            halo_r,
                            badge.halo_color,
                        );
                        p.rounded(
                            Rect::new(bx - dot_r, by - dot_r, dot_r * 2.0, dot_r * 2.0),
                            dot_r,
                            badge.dot_color,
                        );
                    }
                }
            }
        });

        if resp.hovered() {
            ui.set_cursor(CursorIcon::Pointer);
        }
        ui.tooltip(&resp, tip);
        (canvas_activated(ui, &resp, false), resp)
    })
}

/// Clickable completion circle (`○` active / solid check completed / minus dropped) on task rows.
#[cfg(test)]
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
#[cfg(test)]
pub fn completion_circle_button_with_response(
    ui: &mut Ui<'_>,
    palette: &Palette,
    task: &Task,
    effective_flagged: bool,
    urgency: TaskUrgency,
) -> (bool, Response) {
    let spec = StatusCircleSpec::from_task(task, effective_flagged, urgency, false);
    completion_circle_button_with_spec(ui, task.id, &task.title, spec, palette)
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

#[cfg(test)]
mod tests {
    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{App, Context, Key, Locale, Offscreen, Theme, Ui};
    use fovea_core::{
        EffectiveTaskAttributes, OrderMode, RepeatAnchor, RepeatRule, RepeatUnit, Task,
        TaskAvailability, TaskItemView, TaskLifecycleStatus, TaskUrgency, UtcTimestamp,
    };
    use uuid::Uuid;

    use super::{
        STATUS_CIRCLE_SIZE, StatusCircleSpec, completion_circle_button,
        completion_circle_button_with_response, completion_circle_button_with_spec,
        resolve_status_circle_visual,
    };
    use crate::theme::Palette;

    fn sample_task(title: &str, repeating: bool) -> Task {
        let now = UtcTimestamp::now();
        Task {
            id: Uuid::new_v4(),
            title: title.to_string(),
            note: None,
            project_id: None,
            parent_task_id: None,
            order_mode: OrderMode::Parallel,
            sort_key: "a0".to_string(),
            flagged: false,
            defer_at: None,
            planned_at: None,
            due_at: None,
            estimated_minutes: None,
            repeat_rule: repeating.then(|| RepeatRule {
                unit: RepeatUnit::Days,
                interval: 1,
                anchor: RepeatAnchor::FixedSchedule,
                weekdays: Vec::new(),
                anchor_day: None,
                ..RepeatRule::default()
            }),
            notification_offsets_json: None,
            completed_at: None,
            dropped_at: None,
            created_at: now.clone(),
            modified_at: now,
            deleted_at: None,
        }
    }

    fn find_node(ctx: &Context, role: Role, label: &str) -> Option<(AccessRect, Option<String>)> {
        ctx.accessibility()
            .nodes
            .iter()
            .find(|(_, node)| node.role() == role && node.label() == Some(label))
            .and_then(|(_, node)| {
                let bounds = node.bounds()?;
                Some((bounds, node.value().map(str::to_string)))
            })
    }

    fn click_bounds<A: App>(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut A,
        bounds: AccessRect,
    ) {
        let center = (
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        ctx.input.pointer = Some(center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(target, app).drawn);
        ctx.input.pressed = false;
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(target, app).drawn);
        ctx.input.released = false;
    }

    #[test]
    fn status_circle_visual_resolves_repeating_three_dots_in_light_and_dark() {
        for is_dark in [false, true] {
            let palette = Palette::for_dark_mode(is_dark);
            let normal = resolve_status_circle_visual(
                StatusCircleSpec::new(
                    TaskLifecycleStatus::Active,
                    TaskUrgency::None,
                    false,
                    false,
                    false,
                ),
                &palette,
                false,
            );
            assert_eq!(normal.ring_color, palette.circle_stroke);
            assert!(normal.repeat_dots.is_none());
            assert!(normal.dual_flag_badge.is_none());
            assert!(normal.inner_action_group_ring.is_none());

            let repeating = resolve_status_circle_visual(
                StatusCircleSpec::new(
                    TaskLifecycleStatus::Active,
                    TaskUrgency::None,
                    false,
                    true,
                    false,
                ),
                &palette,
                false,
            );
            let dots = repeating
                .repeat_dots
                .expect("repeating active task must render 3 horizontal inner dots");
            let centers = dots.centers;
            let radius = dots.radius;
            assert_eq!(dots.color, palette.circle_stroke);
            assert!((1.1..=1.4).contains(&radius));
            assert!((centers[0].1 - centers[1].1).abs() < f32::EPSILON);
            assert!((centers[1].1 - centers[2].1).abs() < f32::EPSILON);
            assert!(centers[0].0 < centers[1].0 && centers[1].0 < centers[2].0);
            let left_gap = centers[1].0 - centers[0].0;
            let right_gap = centers[2].0 - centers[1].0;
            assert!((left_gap - right_gap).abs() < 1e-4);
            assert!(left_gap > radius * 2.0, "repeat dots must not overlap");
        }
    }

    #[test]
    fn status_circle_visual_preserves_urgency_and_flag_dual_overlay() {
        for is_dark in [false, true] {
            let palette = Palette::for_dark_mode(is_dark);

            // Overdue + Flagged: red outer ring + upper-right orange corner badge + warm tint
            let overdue_flagged = resolve_status_circle_visual(
                StatusCircleSpec::new(
                    TaskLifecycleStatus::Active,
                    TaskUrgency::Overdue,
                    true,
                    false,
                    false,
                ),
                &palette,
                false,
            );
            assert_eq!(overdue_flagged.ring_color, palette.overdue);
            assert!(overdue_flagged.dual_flag_tint_fill.is_some());
            let badge = overdue_flagged
                .dual_flag_badge
                .expect("overdue + flagged must render dual flag overlay badge");
            let (bx, by) = badge.center;
            assert_eq!(badge.dot_color, palette.flag_active);
            assert_eq!(badge.halo_color, palette.stage_bg);
            assert!(badge.halo_radius > badge.dot_radius);
            // Upper-right quadrant relative to center (11, 11), staying cleanly within 0..22.
            let mid = STATUS_CIRCLE_SIZE / 2.0;
            assert!(bx > mid && by < mid);
            assert!(bx + badge.halo_radius <= STATUS_CIRCLE_SIZE && by - badge.halo_radius >= 0.0);

            // DueSoon + Flagged: amber outer ring + orange corner badge
            let due_soon_flagged = resolve_status_circle_visual(
                StatusCircleSpec::new(
                    TaskLifecycleStatus::Active,
                    TaskUrgency::DueSoon,
                    true,
                    false,
                    false,
                ),
                &palette,
                false,
            );
            assert_eq!(due_soon_flagged.ring_color, palette.due_soon);
            assert!(due_soon_flagged.dual_flag_badge.is_some());

            // Flagged only (no urgency): orange outer ring without redundant corner badge
            let flagged_only = resolve_status_circle_visual(
                StatusCircleSpec::new(
                    TaskLifecycleStatus::Active,
                    TaskUrgency::None,
                    true,
                    false,
                    false,
                ),
                &palette,
                false,
            );
            assert_eq!(flagged_only.ring_color, palette.flag_active);
            assert!(flagged_only.dual_flag_badge.is_none());
            assert!(flagged_only.dual_flag_tint_fill.is_none());
        }
    }

    #[test]
    fn status_circle_visual_distinguishes_action_group_and_combined_modifiers() {
        let palette = Palette::for_dark_mode(false);
        let leaf = resolve_status_circle_visual(
            StatusCircleSpec::new(
                TaskLifecycleStatus::Active,
                TaskUrgency::None,
                false,
                false,
                false,
            ),
            &palette,
            false,
        );
        let group = resolve_status_circle_visual(
            StatusCircleSpec::new(
                TaskLifecycleStatus::Active,
                TaskUrgency::None,
                false,
                false,
                true,
            ),
            &palette,
            false,
        );
        assert!(group.outer_stroke_width > leaf.outer_stroke_width);
        let inner = group
            .inner_action_group_ring
            .expect("action group must render inner ring cue");
        assert!(inner.radius > 0.0 && inner.radius < 7.5 && inner.stroke_width > 0.0);

        // Combined: Overdue + Flagged + Repeating + ActionGroup
        let combined = resolve_status_circle_visual(
            StatusCircleSpec::new(
                TaskLifecycleStatus::Active,
                TaskUrgency::Overdue,
                true,
                true,
                true,
            ),
            &palette,
            false,
        );
        let g_inner = combined.inner_action_group_ring.unwrap();
        let dots = combined.repeat_dots.unwrap();
        let mid = STATUS_CIRCLE_SIZE / 2.0;
        let max_dot_extent = (dots.centers[2].0 - mid).abs() + dots.radius;
        let inner_ring_clearance = g_inner.radius - g_inner.stroke_width / 2.0;
        assert!(
            inner_ring_clearance > max_dot_extent,
            "inner action group ring ({inner_ring_clearance}) must clear repeating dots ({max_dot_extent})"
        );
        assert!(combined.dual_flag_badge.is_some());
    }

    #[test]
    fn status_circle_spec_from_task_item_aria_and_tooltips() {
        let task = sample_task("每周例会汇总", true);
        let item = TaskItemView {
            task,
            project_title: Some("研发".to_string()),
            project_type: None,
            project_status: None,
            has_closed_ancestor: false,
            tags: Vec::new(),
            effective: EffectiveTaskAttributes {
                effective_flagged: true,
                ..EffectiveTaskAttributes::default()
            },
            due_soon_days: 2,
            availability: TaskAvailability::Available,
            block_reason: None,
            is_next_action: true,
            subtask_count: 3,
            completed_subtask_count: 1,
            depth: 0,
        };
        let spec = StatusCircleSpec::from_task_item(&item, TaskUrgency::Overdue);
        assert!(spec.is_repeating);
        assert!(spec.is_action_group);
        assert!(spec.effective_flagged);
        assert!(spec.is_dual_urgency_flagged());
        let aria = spec.aria_value();
        assert!(aria.contains("活跃"));
        assert!(aria.contains("逾期"));
        assert!(aria.contains("已标注"));
        assert!(aria.contains("重复任务"));
        assert!(aria.contains("行动组"));
        assert!(spec.tooltip().contains("重复任务"));

        let done_spec = StatusCircleSpec::new(
            TaskLifecycleStatus::Completed,
            TaskUrgency::Overdue,
            true,
            true,
            true,
        );
        assert!(!done_spec.is_dual_urgency_flagged());
        assert_eq!(done_spec.aria_value(), "已完成");
        assert_eq!(done_spec.tooltip(), "点击恢复为未完成");

        let dropped_spec = StatusCircleSpec::new(
            TaskLifecycleStatus::Dropped,
            TaskUrgency::None,
            false,
            false,
            false,
        );
        assert_eq!(dropped_spec.aria_value(), "已放弃");
        assert_eq!(dropped_spec.tooltip(), "点击恢复为活跃任务");
    }

    struct CircleGalleryHarness {
        specs: Vec<(Uuid, &'static str, StatusCircleSpec)>,
        clicked: Vec<Uuid>,
    }

    impl App for CircleGalleryHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let palette = Palette::from_theme(&ui.theme());
            ui.row().p(16).gap(12).items_center().children(|ui| {
                for &(id, title, spec) in &self.specs {
                    let (activated, _) =
                        completion_circle_button_with_spec(ui, id, title, spec, &palette);
                    if activated {
                        self.clicked.push(id);
                    }
                }
            });
        }
    }

    #[test]
    fn offscreen_status_circles_render_and_click_hit_all_variants_light_and_dark() {
        let variants: Vec<(Uuid, &'static str, StatusCircleSpec, &'static str)> = vec![
            (
                Uuid::new_v4(),
                "普通动作",
                StatusCircleSpec::new(
                    TaskLifecycleStatus::Active,
                    TaskUrgency::None,
                    false,
                    false,
                    false,
                ),
                "活跃",
            ),
            (
                Uuid::new_v4(),
                "重复动作",
                StatusCircleSpec::new(
                    TaskLifecycleStatus::Active,
                    TaskUrgency::None,
                    false,
                    true,
                    false,
                ),
                "重复任务",
            ),
            (
                Uuid::new_v4(),
                "逾期且标旗",
                StatusCircleSpec::new(
                    TaskLifecycleStatus::Active,
                    TaskUrgency::Overdue,
                    true,
                    false,
                    false,
                ),
                "逾期 · 已标注",
            ),
            (
                Uuid::new_v4(),
                "即将到期且标旗",
                StatusCircleSpec::new(
                    TaskLifecycleStatus::Active,
                    TaskUrgency::DueSoon,
                    true,
                    false,
                    false,
                ),
                "即将到期 · 已标注",
            ),
            (
                Uuid::new_v4(),
                "行动组容器",
                StatusCircleSpec::new(
                    TaskLifecycleStatus::Active,
                    TaskUrgency::None,
                    false,
                    false,
                    true,
                ),
                "行动组",
            ),
            (
                Uuid::new_v4(),
                "已完成任务",
                StatusCircleSpec::new(
                    TaskLifecycleStatus::Completed,
                    TaskUrgency::None,
                    false,
                    false,
                    false,
                ),
                "已完成",
            ),
            (
                Uuid::new_v4(),
                "已放弃任务",
                StatusCircleSpec::new(
                    TaskLifecycleStatus::Dropped,
                    TaskUrgency::None,
                    false,
                    false,
                    false,
                ),
                "已放弃",
            ),
        ];

        for (theme, scale) in [(Theme::light(), 1.0f32), (Theme::dark(), 1.5f32)] {
            let mut harness = CircleGalleryHarness {
                specs: variants.iter().map(|&(id, t, s, _)| (id, t, s)).collect(),
                clicked: Vec::new(),
            };
            let mut ctx = Context::new(theme);
            ctx.set_locale(Locale::zh_cn());
            let mut target = Offscreen::new(640.0, 120.0, scale).unwrap();
            assert!(ctx.frame(&mut target, &mut harness).drawn);
            assert!(ctx.frame(&mut target, &mut harness).drawn);

            for &(id, title, _, expected_val_part) in &variants {
                let label = format!("完成状态：{title}");
                let (bounds, value) = find_node(&ctx, Role::CheckBox, &label)
                    .unwrap_or_else(|| panic!("missing checkbox node for {title}"));
                assert!(
                    value
                        .as_deref()
                        .is_some_and(|v| v.contains(expected_val_part)),
                    "expected aria_value for {title} to contain '{expected_val_part}', got {value:?}"
                );
                harness.clicked.clear();
                click_bounds(&mut ctx, &mut target, &mut harness, bounds);
                assert_eq!(
                    harness.clicked,
                    vec![id],
                    "clicking {title} must hit only its own status circle"
                );
            }
        }
    }

    struct CompatHarness {
        task: Task,
        compat_clicks: usize,
        with_resp_clicks: usize,
    }

    impl App for CompatHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let palette = Palette::from_theme(&ui.theme());
            ui.row().p(16).gap(16).items_center().children(|ui| {
                if ui.key("compat_a", |ui| {
                    completion_circle_button(ui, &palette, &self.task, true, TaskUrgency::Overdue)
                }) {
                    self.compat_clicks += 1;
                }
                let (clicked, _) = ui.key("compat_b", |ui| {
                    completion_circle_button_with_response(
                        ui,
                        &palette,
                        &self.task,
                        false,
                        TaskUrgency::None,
                    )
                });
                if clicked {
                    self.with_resp_clicks += 1;
                }
            });
        }
    }

    #[test]
    fn offscreen_compat_wrappers_delegate_and_stay_repaint_idle_for_30_frames() {
        let mut harness = CompatHarness {
            task: sample_task("每日巡检", true),
            compat_clicks: 0,
            with_resp_clicks: 0,
        };
        let mut ctx = Context::new(Theme::light());
        ctx.set_locale(Locale::zh_cn());
        let mut target = Offscreen::new(400.0, 100.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // Both wrappers inherit repeating semantics from `Task`.
        let matching: Vec<(AccessRect, Option<String>)> = ctx
            .accessibility()
            .nodes
            .iter()
            .filter(|(_, n)| n.role() == Role::CheckBox && n.label() == Some("完成状态：每日巡检"))
            .filter_map(|(_, n)| Some((n.bounds()?, n.value().map(str::to_string))))
            .collect();
        assert_eq!(matching.len(), 2);
        assert!(
            matching
                .iter()
                .all(|(_, v)| v.as_deref().is_some_and(|s| s.contains("重复任务")))
        );

        click_bounds(&mut ctx, &mut target, &mut harness, matching[0].0);
        assert_eq!(harness.compat_clicks, 1);
        assert_eq!(harness.with_resp_clicks, 0);

        click_bounds(&mut ctx, &mut target, &mut harness, matching[1].0);
        assert_eq!(harness.compat_clicks, 1);
        assert_eq!(harness.with_resp_clicks, 1);

        // Move pointer away and verify 30 consecutive steady-state frames emit repaint == false.
        ctx.input.pointer = None;
        let _ = ctx.frame(&mut target, &mut harness);
        let _ = ctx.frame(&mut target, &mut harness);
        for frame_idx in 0..30 {
            let outcome = ctx.frame(&mut target, &mut harness);
            assert!(
                !outcome.repaint,
                "status circle steady-state frame {frame_idx} unexpectedly requested repaint"
            );
        }
    }

    struct KeyboardCircleHarness {
        id: Uuid,
        spec: StatusCircleSpec,
        activations: usize,
    }

    impl App for KeyboardCircleHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let palette = Palette::from_theme(&ui.theme());
            ui.row().p(12).children(|ui| {
                let (activated, _) = completion_circle_button_with_spec(
                    ui,
                    self.id,
                    "键盘激活任务",
                    self.spec,
                    &palette,
                );
                if activated {
                    self.activations += 1;
                }
            });
        }
    }

    #[test]
    fn offscreen_status_circle_activates_via_keyboard_space_after_focus() {
        let mut harness = KeyboardCircleHarness {
            id: Uuid::new_v4(),
            spec: StatusCircleSpec::new(
                TaskLifecycleStatus::Active,
                TaskUrgency::DueSoon,
                true,
                true,
                true,
            ),
            activations: 0,
        };
        let mut ctx = Context::new(Theme::dark());
        ctx.set_locale(Locale::zh_cn());
        let mut target = Offscreen::new(300.0, 90.0, 1.5).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        let (bounds, _) = find_node(&ctx, Role::CheckBox, "完成状态：键盘激活任务").unwrap();
        click_bounds(&mut ctx, &mut target, &mut harness, bounds);
        assert_eq!(harness.activations, 1);

        // Now focused: pressing Space activates it a second time via keyboard.
        ctx.input.push_key(Key::Space);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert_eq!(harness.activations, 2);
    }
}
