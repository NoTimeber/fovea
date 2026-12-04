//! Topbar "显示" (Display Options) popover panel (`F-56` availability filter & `F-80` due-soon
//! threshold), project execution & auto-complete controls (`F-22` / `F-24`), action-group subtask
//! controls (`F-12`), and main-stage availability/blocking status badges.
//!
//! All components render strictly from in-memory state with zero SQLite I/O and emit typed
//! actions for the host shell (`FoveaApp` / `inspector.rs`) to persist.

use chrono::Datelike;
use cpui::accesskit::Role;
use cpui::{Color, CursorIcon, Font, FontWeight, IconName, Key, Rect, Sizing, Style, Ui};
use fovea_core::{
    DEFAULT_DUE_SOON_DAYS, FloatingLocalDateTime, OrderMode, ProjectType, TaskViewFilter,
};

use crate::theme::{COLOR_INBOX, COLOR_PROJECTS, COLOR_TAGS, Palette};
use crate::views::AppCommand;
use crate::widgets::{canvas_activated, focusable_button_canvas};

/// Quick due-soon threshold presets (in days) shown in the topbar Display popover (`F-80`).
pub const DUE_SOON_PRESETS: [u32; 5] = [1, 2, 3, 7, 14];

/// Minimum allowed custom due-soon threshold in days.
pub const DUE_SOON_MIN_DAYS: u32 = 1;

/// Maximum allowed custom due-soon threshold in days.
pub const DUE_SOON_MAX_DAYS: u32 = 365;

const COLOR_TRANSPARENT: Color = Color::hex(0x000000).alpha(0.0);
const COLOR_WHITE: Color = Color::hex(0xFFFFFF);

// ---------------------------------------------------------------------------
// 1. Topbar Display Options Popover (`F-56` & `F-80`)
// ---------------------------------------------------------------------------

/// Four-level availability filter rendered in the topbar "显示" popover (`F-56`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ViewAvailabilityFilter {
    /// Only the immediate next executable action(s) in each container.
    NextOnly,
    /// Only immediately actionable tasks (hides future-deferred, on-hold, and sequentially blocked).
    Available,
    /// All unfinished, non-dropped tasks (including deferred and blocked).
    #[default]
    Remaining,
    /// All tasks in the current view including completed and dropped items.
    All,
}

impl ViewAvailabilityFilter {
    /// All filter modes in segmented-bar display order.
    pub const ALL: [Self; 4] = [Self::NextOnly, Self::Available, Self::Remaining, Self::All];

    /// Short Simplified Chinese segmented-control label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::NextOnly => "仅下一步",
            Self::Available => "仅可执行",
            Self::Remaining => "剩余",
            Self::All => "全部",
        }
    }

    /// Descriptive Simplified Chinese subtitle shown beneath the filter segmented bar.
    pub const fn description(self) -> &'static str {
        match self {
            Self::NextOnly => {
                "仅展示各项目或动作组当前的第一个可执行下一步，适合聚焦当下立即动手的唯一重点。"
            }
            Self::Available => {
                "仅展示当前可立即动手的任务，自动隐藏推迟未到期、项目已搁置与前序阻塞项。"
            }
            Self::Remaining => {
                "展示全部未完成且未放弃的任务，包含推迟未到期与等待前序动作的阻塞项。"
            }
            Self::All => "展示当前视图中的全部任务，包含已完成与已放弃的历史项。",
        }
    }

    /// Canonical wire string for persistence in `settings`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NextOnly => "next_only",
            Self::Available => "available",
            Self::Remaining => "remaining",
            Self::All => "all",
        }
    }

    /// Parses a persisted filter string (case-insensitive).
    pub fn from_str_loose(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "next" | "next_only" | "nextonly" | "first_available" => Some(Self::NextOnly),
            "available" | "actionable" => Some(Self::Available),
            "remaining" | "incomplete" | "active" => Some(Self::Remaining),
            "all" | "everything" => Some(Self::All),
            _ => None,
        }
    }

    /// Converts a domain [`TaskViewFilter`] into the 4-level popover filter.
    pub const fn from_core(filter: TaskViewFilter) -> Self {
        match filter {
            TaskViewFilter::NextOnly => Self::NextOnly,
            TaskViewFilter::AvailableOnly => Self::Available,
            TaskViewFilter::Remaining => Self::Remaining,
            TaskViewFilter::All => Self::All,
        }
    }

    /// Converts this 4-level popover filter into a domain [`TaskViewFilter`].
    pub const fn to_core(self) -> TaskViewFilter {
        match self {
            Self::NextOnly => TaskViewFilter::NextOnly,
            Self::Available => TaskViewFilter::AvailableOnly,
            Self::Remaining => TaskViewFilter::Remaining,
            Self::All => TaskViewFilter::All,
        }
    }
}

/// In-memory UI state for the topbar "显示" popover panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayOptionsState {
    /// Active 4-level availability filter (`仅下一步 | 仅可执行 | 剩余 | 全部`).
    pub filter: ViewAvailabilityFilter,
    /// Configured `due_soon_days` highlight window (`1..=365`, default `2`).
    pub due_soon_days: u32,
    /// Editable text buffer for custom due-soon days input.
    pub due_soon_text: String,
    /// Focus tracking flag for committing custom days on blur.
    pub due_soon_was_focused: bool,
}

impl Default for DisplayOptionsState {
    fn default() -> Self {
        Self::new(ViewAvailabilityFilter::Remaining, DEFAULT_DUE_SOON_DAYS)
    }
}

impl DisplayOptionsState {
    /// Creates a new [`DisplayOptionsState`] clamped to valid due-soon bounds.
    pub fn new(filter: ViewAvailabilityFilter, due_soon_days: u32) -> Self {
        let clamped = due_soon_days.clamp(DUE_SOON_MIN_DAYS, DUE_SOON_MAX_DAYS);
        Self {
            filter,
            due_soon_days: clamped,
            due_soon_text: clamped.to_string(),
            due_soon_was_focused: false,
        }
    }

    /// Synchronizes state from persisted settings without interrupting an actively focused input.
    pub fn sync_from(&mut self, filter: ViewAvailabilityFilter, due_soon_days: u32) {
        self.filter = filter;
        let clamped = due_soon_days.clamp(DUE_SOON_MIN_DAYS, DUE_SOON_MAX_DAYS);
        self.due_soon_days = clamped;
        if !self.due_soon_was_focused {
            self.due_soon_text = clamped.to_string();
        }
    }
}

/// Deferred action emitted by [`render_display_options_panel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayPanelAction {
    /// User switched the view availability filter (`F-56`).
    SetViewFilter(ViewAvailabilityFilter),
    /// User updated the "即将到期" highlight threshold in days (`F-80`).
    SetDueSoonDays(u32),
    /// Validation message for invalid custom due-soon day input.
    ReportValidationError(String),
}

/// Parses a user-entered custom due-soon days string (`1..=365`).
pub fn parse_due_soon_days_input(raw: &str) -> Result<u32, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "即将到期天数不能为空，请输入 {DUE_SOON_MIN_DAYS} 至 {DUE_SOON_MAX_DAYS} 的正整数。"
        ));
    }
    let parsed = trimmed.parse::<u32>().map_err(|_| {
        format!(
            "即将到期天数格式无效，请输入 {DUE_SOON_MIN_DAYS} 至 {DUE_SOON_MAX_DAYS} 的正整数。"
        )
    })?;
    if !(DUE_SOON_MIN_DAYS..=DUE_SOON_MAX_DAYS).contains(&parsed) {
        return Err(format!(
            "即将到期天数需在 {DUE_SOON_MIN_DAYS} 至 {DUE_SOON_MAX_DAYS} 之间。"
        ));
    }
    Ok(parsed)
}

/// Renders the topbar "显示" popover content: 3-state availability filter (`F-56`) and
/// "即将到期" highlight threshold presets + custom stepper (`F-80`).
pub fn render_display_options_panel(
    ui: &mut Ui<'_>,
    state: &mut DisplayOptionsState,
) -> Vec<DisplayPanelAction> {
    let palette = Palette::from_theme(&ui.theme());
    render_display_options_panel_with_palette(ui, &palette, state)
}

/// Crate-internal helper reusing an already-resolved [`Palette`].
pub(crate) fn render_display_options_panel_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut DisplayOptionsState,
) -> Vec<DisplayPanelAction> {
    let mut actions = Vec::new();

    ui.column().w_fill().min_w(0).p(10).gap(10).children(|ui| {
        // Panel title row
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
                        ui.icon(IconName::Eye)
                            .size(14)
                            .text_color(palette.toolbar_active_fg);
                        ui.text("显示选项")
                            .w_fill()
                            .text_size(13)
                            .font_semibold()
                            .text_color(palette.text_primary)
                            .truncate();
                    });
                ui.text(state.filter.label())
                    .text_size(11)
                    .font_medium()
                    .text_color(palette.toolbar_active_fg);
            });

        // Section 1: Availability 3-level filter (`仅可执行 | 剩余 | 全部`)
        ui.column().w_fill().min_w(0).gap(5).children(|ui| {
            ui.text("任务状态过滤")
                .w_fill()
                .text_size(12)
                .font_semibold()
                .text_color(palette.text_primary);

            if let Some(next_filter) =
                availability_filter_segmented_control(ui, palette, state.filter)
                && next_filter != state.filter
            {
                state.filter = next_filter;
                actions.push(DisplayPanelAction::SetViewFilter(next_filter));
            }

            ui.column()
                .w_fill()
                .min_w(0)
                .px(8)
                .py(6)
                .bg(palette.inspector_pill_bg)
                .border(1, palette.inspector_border)
                .rounded(6)
                .children(|ui| {
                    ui.text(state.filter.description())
                        .w_fill()
                        .text_size(11)
                        .text_color(palette.text_secondary);
                });
        });

        ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

        // Section 2: Due-soon threshold presets (`1 天 | 2 天 | 3 天 | 7 天 | 14 天`) + custom
        ui.column().w_fill().min_w(0).gap(6).children(|ui| {
            ui.row()
                .w_fill()
                .min_w(0)
                .justify_between()
                .items_center()
                .gap(8)
                .children(|ui| {
                    ui.text("即将到期高亮阈值")
                        .w_fill()
                        .text_size(12)
                        .font_semibold()
                        .text_color(palette.text_primary)
                        .truncate();
                    ui.text(format!("未来 {} 天内", state.due_soon_days))
                        .text_size(11)
                        .font_semibold()
                        .text_color(palette.due_soon);
                });

            if let Some(preset_days) = due_soon_presets_bar(ui, palette, state.due_soon_days)
                && preset_days != state.due_soon_days
            {
                state.due_soon_days = preset_days;
                state.due_soon_text = preset_days.to_string();
                actions.push(DisplayPanelAction::SetDueSoonDays(preset_days));
            }

            // Custom stepper + text input
            ui.row()
                .w_fill()
                .min_w(0)
                .gap(8)
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text("自定义天数")
                        .w_fill()
                        .text_size(11)
                        .text_color(palette.text_secondary)
                        .truncate();

                    ui.row().gap(5).items_center().children(|ui| {
                        if mini_stepper_button(
                            ui,
                            palette,
                            IconName::Minus,
                            "减少即将到期天数",
                            "减少 1 天",
                            state.due_soon_days <= DUE_SOON_MIN_DAYS,
                        ) {
                            let next = (state.due_soon_days - 1).max(DUE_SOON_MIN_DAYS);
                            state.due_soon_days = next;
                            state.due_soon_text = next.to_string();
                            actions.push(DisplayPanelAction::SetDueSoonDays(next));
                        }

                        let resp = ui
                            .text_input(&mut state.due_soon_text)
                            .small()
                            .w(54)
                            .placeholder("2")
                            .aria_label("即将到期自定义天数")
                            .response();
                        let blurred = state.due_soon_was_focused && !resp.focused();
                        state.due_soon_was_focused = resp.focused();

                        if resp.submitted() || blurred {
                            match parse_due_soon_days_input(&state.due_soon_text) {
                                Ok(parsed) => {
                                    state.due_soon_text = parsed.to_string();
                                    if parsed != state.due_soon_days {
                                        state.due_soon_days = parsed;
                                        actions.push(DisplayPanelAction::SetDueSoonDays(parsed));
                                    }
                                }
                                Err(msg) => {
                                    state.due_soon_text = state.due_soon_days.to_string();
                                    actions.push(DisplayPanelAction::ReportValidationError(msg));
                                }
                            }
                        }

                        if mini_stepper_button(
                            ui,
                            palette,
                            IconName::Plus,
                            "增加即将到期天数",
                            "增加 1 天",
                            state.due_soon_days >= DUE_SOON_MAX_DAYS,
                        ) {
                            let next = (state.due_soon_days + 1).min(DUE_SOON_MAX_DAYS);
                            state.due_soon_days = next;
                            state.due_soon_text = next.to_string();
                            actions.push(DisplayPanelAction::SetDueSoonDays(next));
                        }

                        ui.text("天").text_size(11).text_color(palette.text_muted);
                    });
                });

            ui.text("截止日期落入此窗口的未终结任务将以暖琥珀色高亮提醒。")
                .w_fill()
                .text_size(11)
                .text_color(palette.text_muted);
        });
    });

    actions
}

// ---------------------------------------------------------------------------
// 2. Project Type (`F-22`) & Auto-Complete (`F-24`) Inspector Card
// ---------------------------------------------------------------------------

/// UI state for a project's execution ordering (`F-22`) and auto-complete switch (`F-24`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectExecutionState {
    pub project_type: ProjectType,
    pub completed_by_children: bool,
}

impl Default for ProjectExecutionState {
    fn default() -> Self {
        Self {
            project_type: ProjectType::Parallel,
            completed_by_children: false,
        }
    }
}

impl ProjectExecutionState {
    /// Returns whether auto-completion is effectively active.
    ///
    /// Per `F-24`, `ProjectType::SingleActions` never auto-completes even if
    /// `completed_by_children` was previously enabled.
    pub const fn effective_auto_complete(&self) -> bool {
        self.completed_by_children && !matches!(self.project_type, ProjectType::SingleActions)
    }

    /// Returns `true` when the auto-complete toggle must be disabled.
    pub const fn auto_complete_disabled(&self) -> bool {
        matches!(self.project_type, ProjectType::SingleActions)
    }
}

/// Deferred action emitted by [`render_project_execution_card`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectExecutionAction {
    /// User changed the project execution type (`F-22`).
    SetProjectType(ProjectType),
    /// User toggled "完成最后一个动作时自动完成项目" (`F-24`).
    SetCompletedByChildren(bool),
}

/// Concise Simplified Chinese label for [`ProjectType`] inside the execution card.
pub const fn project_execution_type_label(ty: ProjectType) -> &'static str {
    match ty {
        ProjectType::Parallel => "并行项目",
        ProjectType::Sequential => "顺序项目",
        ProjectType::SingleActions => "单项列表",
    }
}

/// Semantic explanation for [`ProjectType`] displayed beneath the 3-state selector.
pub const fn project_execution_type_hint(ty: ProjectType) -> &'static str {
    match ty {
        ProjectType::Parallel => "并行项目：项目内所有未阻塞的子动作可同时推进。",
        ProjectType::Sequential => {
            "顺序项目：仅首个未完成且未放弃的子动作可执行，后续动作自动排队等待。"
        }
        ProjectType::SingleActions => {
            "单项列表：汇集彼此独立的零散行动，所有可执行任务均视为「下一步」。"
        }
    }
}

/// Renders the OmniFocus 4-styled white rounded card for Project Type (`F-22`) and
/// Project Auto-Complete (`F-24`), automatically disabling auto-complete for `SingleActions`.
pub fn render_project_execution_card(
    ui: &mut Ui<'_>,
    state: &mut ProjectExecutionState,
) -> Vec<ProjectExecutionAction> {
    let palette = Palette::from_theme(&ui.theme());
    render_project_execution_card_with_palette(ui, &palette, state)
}

/// Crate-internal helper reusing an already-resolved [`Palette`].
pub(crate) fn render_project_execution_card_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut ProjectExecutionState,
) -> Vec<ProjectExecutionAction> {
    let mut actions = Vec::new();
    let accent = if palette.is_dark {
        Color::hex(0x53A8FF)
    } else {
        COLOR_PROJECTS
    };

    ui.column()
        .w_fill()
        .min_w(0)
        .p(8)
        .gap(6)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            // Header row
            ui.row()
                .w_fill()
                .min_w(0)
                .justify_between()
                .items_center()
                .gap(8)
                .children(|ui| {
                    let type_icon = match state.project_type {
                        ProjectType::Parallel => IconName::List,
                        ProjectType::Sequential => IconName::ListOrdered,
                        ProjectType::SingleActions => IconName::Layers,
                    };
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .gap(5)
                        .items_center()
                        .children(|ui| {
                            ui.icon(type_icon).size(13).text_color(accent);
                            ui.text("项目执行方式")
                                .w_fill()
                                .text_size(13)
                                .font_semibold()
                                .text_color(palette.text_primary)
                                .truncate();
                        });
                    ui.text(project_execution_type_label(state.project_type))
                        .text_size(11)
                        .font_medium()
                        .text_color(accent);
                });

            // 3-state Project Type segmented bar: `并行项目 | 顺序项目 | 单项列表`
            if let Some(next_type) = project_type_selector_bar(ui, palette, state.project_type)
                && next_type != state.project_type
            {
                state.project_type = next_type;
                actions.push(ProjectExecutionAction::SetProjectType(next_type));
            }

            // Semantic explanation
            ui.text(project_execution_type_hint(state.project_type))
                .w_fill()
                .text_size(11)
                .text_color(palette.text_muted);

            ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

            // F-24 Auto-complete toggle (disabled for SingleActions)
            let disabled = state.auto_complete_disabled();
            let effective_on = state.effective_auto_complete();
            let subtitle = if disabled {
                "单项列表不自动完成，已自动禁用此开关"
            } else if effective_on {
                "最后一个动作完成后，项目将自动标记为已完成"
            } else {
                "所有动作完成后仍保留项目进行中，待回顾时手动收尾"
            };

            if auto_complete_switch_row(ui, palette, accent, effective_on, disabled, subtitle) {
                let next_val = !state.completed_by_children;
                state.completed_by_children = next_val;
                actions.push(ProjectExecutionAction::SetCompletedByChildren(next_val));
            }
        });

    actions
}

// ---------------------------------------------------------------------------
// 3. Action-Group (Subtask) Control Bar (`F-12`)
// ---------------------------------------------------------------------------

/// UI state for the subtask / action-group control bar (`F-12`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SubtaskControlState {
    /// Child execution ordering when this task acts as an action group.
    pub order_mode: OrderMode,
    /// Number of direct non-deleted child subtasks.
    pub child_count: usize,
    /// Whether this task can be indented beneath its preceding sibling (`Ctrl+]` / `⌘]`).
    pub can_indent: bool,
    /// Whether this task currently has a parent task and can be promoted (`Ctrl+[` / `⌘[`).
    pub can_outdent: bool,
}

/// Deferred action emitted by [`render_subtask_control_bar`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtaskControlAction {
    /// Switch child ordering mode between parallel and sequential (`F-12`).
    SetOrderMode(OrderMode),
    /// Create a new subtask beneath the current task.
    AddSubtask,
    /// Indent the current task as a child of its preceding sibling (`Ctrl+]` / `⌘]`).
    IndentTask,
    /// Outdent (promote) the current task one level up (`Ctrl+[` / `⌘[`).
    OutdentTask,
}

/// Renders the Action Group (Subtask) control card: `并行子任务 | 顺序子任务` segmented control
/// plus quick action buttons (`+ 添加子动作`, `缩进为子动作`, `提升层级`) whose tooltips name the
/// keymap's keys.
pub fn render_subtask_control_bar(
    ui: &mut Ui<'_>,
    state: &mut SubtaskControlState,
) -> Vec<SubtaskControlAction> {
    let palette = Palette::from_theme(&ui.theme());
    render_subtask_control_bar_with_palette(ui, &palette, state)
}

/// Crate-internal helper reusing an already-resolved [`Palette`].
pub(crate) fn render_subtask_control_bar_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut SubtaskControlState,
) -> Vec<SubtaskControlAction> {
    let mut actions = Vec::new();
    let accent = if palette.is_dark {
        Color::hex(0x9E77ED)
    } else {
        COLOR_TAGS
    };

    ui.column()
        .w_fill()
        .min_w(0)
        .p(10)
        .gap(8)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            // Header row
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
                            ui.icon(IconName::ListTree).size(13).text_color(accent);
                            ui.text("行动组与子动作")
                                .w_fill()
                                .text_size(13)
                                .font_semibold()
                                .text_color(palette.text_primary)
                                .truncate();
                        });
                    let count_label = if state.child_count == 0 {
                        "无子动作".to_string()
                    } else {
                        format!("{} 个子动作", state.child_count)
                    };
                    ui.text(&count_label)
                        .text_size(11)
                        .text_color(palette.text_muted);
                });

            // 2-state subtask order selector: `并行子任务 | 顺序子任务`
            if let Some(next_mode) = subtask_order_segmented_control(ui, palette, state.order_mode)
                && next_mode != state.order_mode
            {
                state.order_mode = next_mode;
                actions.push(SubtaskControlAction::SetOrderMode(next_mode));
            }

            let order_hint = match state.order_mode {
                OrderMode::Parallel => "并行子任务：所有未阻塞的子动作可同时执行。",
                OrderMode::Sequential => {
                    "顺序子任务：仅首个未完成且未放弃的子动作可执行，完成后解锁下一项。"
                }
            };
            ui.text(order_hint)
                .w_fill()
                .text_size(11)
                .text_color(palette.text_muted);

            // Tooltips name the keymap's live keys (`Tab` itself moves focus between widgets).
            let key_hint = |ui: &Ui<'_>, command: AppCommand| {
                ui.key_for(command)
                    .map(|key| format!(" ({key})"))
                    .unwrap_or_default()
            };
            let add_tip = format!(
                "在当前任务下新建一条子动作（使其成为行动组）{}",
                key_hint(ui, AppCommand::AddSubtask)
            );
            let indent_tip = if state.can_indent {
                format!(
                    "缩进为上一条同级任务的子动作{}",
                    key_hint(ui, AppCommand::IndentTask)
                )
            } else {
                "当前任务无前序同级任务或已达最大层级深度".to_string()
            };
            let outdent_tip = if state.can_outdent {
                format!(
                    "将当前子动作提升一级{}",
                    key_hint(ui, AppCommand::OutdentTask)
                )
            } else {
                "当前任务已位于顶层，无法继续提升".to_string()
            };

            // Quick add-subtask button
            if hierarchy_action_button(
                ui,
                palette,
                IconName::Plus,
                "+ 添加子动作",
                "添加子动作",
                &add_tip,
                false,
                true,
                accent,
            ) {
                actions.push(SubtaskControlAction::AddSubtask);
            }

            // Indent & outdent buttons
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                if hierarchy_action_button(
                    ui,
                    palette,
                    IconName::Indent,
                    "缩进为子动作",
                    "缩进为子动作",
                    &indent_tip,
                    !state.can_indent,
                    false,
                    accent,
                ) {
                    actions.push(SubtaskControlAction::IndentTask);
                }

                if hierarchy_action_button(
                    ui,
                    palette,
                    IconName::Outdent,
                    "提升层级",
                    "提升层级",
                    &outdent_tip,
                    !state.can_outdent,
                    false,
                    accent,
                ) {
                    actions.push(SubtaskControlAction::OutdentTask);
                }
            });
        });

    actions
}

// ---------------------------------------------------------------------------
// 4. Main-Stage Availability / Blocking Visual Badges
// ---------------------------------------------------------------------------

/// Visual availability or blocking state badge rendered on main-stage task rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AvailabilityBadgeKind {
    /// Actionable "next action" (`下一步`).
    NextAction,
    /// Blocked by a future effective defer date (`推迟至 MM/DD`).
    DeferredUntil(String),
    /// Blocked by an earlier unfinished sibling in a sequential project or action group (`等待前序动作`).
    WaitingOnPreceding,
    /// Blocked because its owning project is on hold (`项目已搁置`).
    ProjectOnHold,
    /// Blocked because an attached tag (or ancestor tag) is on hold (`标签已搁置`).
    TagOnHold,
    /// Container parent task blocked while unfinished subtasks remain (`行动组 · N 项`).
    ActionGroupContainer { remaining_children: usize },
}

impl AvailabilityBadgeKind {
    /// Constructs a [`Self::DeferredUntil`] badge formatted as `MM/DD` from a floating local
    /// schedule timestamp.
    pub fn deferred_from_schedule(defer_at: &FloatingLocalDateTime) -> Self {
        let naive = defer_at.to_naive();
        Self::DeferredUntil(format!("{:02}/{:02}", naive.month(), naive.day()))
    }
}

/// Formats the concise Simplified Chinese text shown inside [`render_availability_badge`].
pub fn format_availability_badge_label(kind: &AvailabilityBadgeKind) -> String {
    match kind {
        AvailabilityBadgeKind::NextAction => "下一步".to_string(),
        AvailabilityBadgeKind::DeferredUntil(date) => format!("推迟至 {date}"),
        AvailabilityBadgeKind::WaitingOnPreceding => "等待前序动作".to_string(),
        AvailabilityBadgeKind::ProjectOnHold => "项目已搁置".to_string(),
        AvailabilityBadgeKind::TagOnHold => "标签已搁置".to_string(),
        AvailabilityBadgeKind::ActionGroupContainer { remaining_children } => {
            format!("行动组 · {remaining_children} 项")
        }
    }
}

/// Renders a compact, high-contrast status badge on main-stage task rows clearly distinguishing
/// `下一步`, `推迟至 MM/DD`, `等待前序动作`, `项目已搁置`, and `行动组 · N 项`.
///
/// Returns `true` if clicked so surrounding task row selection stays seamless.
pub fn render_availability_badge(
    ui: &mut Ui<'_>,
    kind: &AvailabilityBadgeKind,
    selected: bool,
) -> bool {
    let palette = Palette::from_theme(&ui.theme());
    render_availability_badge_with_palette(ui, &palette, kind, selected)
}

/// Crate-internal helper reusing an already-resolved [`Palette`].
pub(crate) fn render_availability_badge_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    kind: &AvailabilityBadgeKind,
    selected: bool,
) -> bool {
    let label = format_availability_badge_label(kind);
    let (icon, fg, bg, border, tooltip) = match kind {
        AvailabilityBadgeKind::NextAction => {
            let fg = if palette.is_dark {
                Color::hex(0x4ADE80)
            } else {
                Color::hex(0x15803D)
            };
            let bg = fg.alpha(if selected {
                if palette.is_dark { 0.24 } else { 0.16 }
            } else if palette.is_dark {
                0.16
            } else {
                0.11
            });
            let border = fg.alpha(if palette.is_dark { 0.45 } else { 0.34 });
            (IconName::Play, fg, bg, border, "下一步动作：当前可立即执行")
        }
        AvailabilityBadgeKind::DeferredUntil(_) => {
            let fg = if palette.is_dark {
                Color::hex(0x93C5FD)
            } else {
                COLOR_INBOX
            };
            let bg = fg.alpha(if selected {
                if palette.is_dark { 0.22 } else { 0.15 }
            } else if palette.is_dark {
                0.14
            } else {
                0.10
            });
            let border = fg.alpha(if palette.is_dark { 0.42 } else { 0.32 });
            (
                IconName::Clock,
                fg,
                bg,
                border,
                "推迟未到期：到达推迟日期后自动转为可执行",
            )
        }
        AvailabilityBadgeKind::WaitingOnPreceding => {
            let fg = if palette.is_dark {
                Color::hex(0xCBD5E1)
            } else {
                palette.text_secondary
            };
            let bg = palette.text_muted.alpha(if selected {
                if palette.is_dark { 0.26 } else { 0.18 }
            } else if palette.is_dark {
                0.18
            } else {
                0.12
            });
            let border = palette.text_muted.alpha(0.38);
            (
                IconName::Hourglass,
                fg,
                bg,
                border,
                "顺序阻塞：需先完成或放弃前序动作",
            )
        }
        AvailabilityBadgeKind::ProjectOnHold => {
            let fg = palette.status_on_hold;
            let bg = fg.alpha(if selected {
                if palette.is_dark { 0.24 } else { 0.18 }
            } else if palette.is_dark {
                0.16
            } else {
                0.12
            });
            let border = fg.alpha(0.42);
            (
                IconName::Pause,
                fg,
                bg,
                border,
                "所属项目当前已搁置，恢复项目后变为可执行",
            )
        }
        AvailabilityBadgeKind::TagOnHold => {
            let fg = palette.status_on_hold;
            let bg = fg.alpha(if selected {
                if palette.is_dark { 0.24 } else { 0.18 }
            } else if palette.is_dark {
                0.16
            } else {
                0.12
            });
            let border = fg.alpha(0.42);
            (
                IconName::Pause,
                fg,
                bg,
                border,
                "关联标签当前已搁置，恢复标签后变为可执行",
            )
        }
        AvailabilityBadgeKind::ActionGroupContainer { .. } => {
            let fg = if palette.is_dark {
                Color::hex(0xC4B5FD)
            } else {
                COLOR_TAGS
            };
            let bg = fg.alpha(if selected { 0.20 } else { 0.12 });
            let border = fg.alpha(0.38);
            (
                IconName::ListTree,
                fg,
                bg,
                border,
                "行动组容器：优先推进其下可执行子动作",
            )
        }
    };

    let (icon_clicked, row_resp) = ui
        .row()
        .px(6)
        .py(1)
        .gap(4)
        .items_center()
        .bg(bg)
        .border(1, border)
        .rounded(999)
        .children_with_response(|ui| {
            let icon_clicked = ui
                .canvas(11, 11)
                .paint(|p| {
                    p.icon(icon, Rect::new(0.0, 0.0, 11.0, 11.0), fg);
                })
                .clicked();
            ui.text(&label).text_size(10.5).font_medium().text_color(fg);
            icon_clicked
        });

    ui.tooltip(&row_resp, tooltip);
    icon_clicked || row_resp.clicked()
}

// ---------------------------------------------------------------------------
// Internal Sub-widgets
// ---------------------------------------------------------------------------

fn availability_filter_segmented_control(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: ViewAvailabilityFilter,
) -> Option<ViewAvailabilityFilter> {
    let mut chosen = None;
    ui.row()
        .w_fill()
        .h(28)
        .p(2)
        .bg(palette.inspector_field_bg)
        .rounded(7)
        .items_center()
        .children(|ui| {
            for (idx, &filter) in ViewAvailabilityFilter::ALL.iter().enumerate() {
                if idx > 0 {
                    let prev_active = ViewAvailabilityFilter::ALL[idx - 1] == current;
                    let this_active = filter == current;
                    let div_color = if prev_active || this_active {
                        COLOR_TRANSPARENT
                    } else {
                        palette.inspector_seg_divider
                    };
                    ui.container(Style::default().w(1).h(14).bg(div_color));
                }
                let aria = format!("显示过滤：{}", filter.label());
                if segment_text_button(
                    ui,
                    palette,
                    filter.label(),
                    &aria,
                    filter.description(),
                    filter == current,
                    false,
                    64.0,
                    24.0,
                ) {
                    chosen = Some(filter);
                }
            }
        });
    chosen
}

fn due_soon_presets_bar(ui: &mut Ui<'_>, palette: &Palette, current_days: u32) -> Option<u32> {
    let mut chosen = None;
    ui.row()
        .w_fill()
        .h(26)
        .p(1)
        .bg(palette.inspector_field_bg)
        .rounded(6)
        .items_center()
        .children(|ui| {
            for (idx, &days) in DUE_SOON_PRESETS.iter().enumerate() {
                if idx > 0 {
                    let prev_active = DUE_SOON_PRESETS[idx - 1] == current_days;
                    let this_active = days == current_days;
                    let div_color = if prev_active || this_active {
                        COLOR_TRANSPARENT
                    } else {
                        palette.inspector_seg_divider
                    };
                    ui.container(Style::default().w(1).h(12).bg(div_color));
                }
                let text = format!("{days} 天");
                let aria = format!("即将到期预设：{days} 天");
                let tip = format!("将即将到期高亮窗口设为未来 {days} 天内");
                if segment_text_button(
                    ui,
                    palette,
                    &text,
                    &aria,
                    &tip,
                    days == current_days,
                    false,
                    48.0,
                    24.0,
                ) {
                    chosen = Some(days);
                }
            }
        });
    chosen
}

fn project_type_selector_bar(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: ProjectType,
) -> Option<ProjectType> {
    const TYPES: [ProjectType; 3] = [
        ProjectType::Parallel,
        ProjectType::Sequential,
        ProjectType::SingleActions,
    ];
    let mut chosen = None;
    ui.row()
        .w_fill()
        .h(28)
        .p(2)
        .bg(palette.inspector_field_bg)
        .rounded(7)
        .items_center()
        .children(|ui| {
            for (idx, &ty) in TYPES.iter().enumerate() {
                if idx > 0 {
                    let prev_active = TYPES[idx - 1] == current;
                    let this_active = ty == current;
                    let div_color = if prev_active || this_active {
                        COLOR_TRANSPARENT
                    } else {
                        palette.inspector_seg_divider
                    };
                    ui.container(Style::default().w(1).h(14).bg(div_color));
                }
                let label = project_execution_type_label(ty);
                let aria = format!("项目类型：{label}");
                let tip = project_execution_type_hint(ty);
                if segment_text_button(
                    ui,
                    palette,
                    label,
                    &aria,
                    tip,
                    ty == current,
                    false,
                    76.0,
                    24.0,
                ) {
                    chosen = Some(ty);
                }
            }
        });
    chosen
}

fn subtask_order_segmented_control(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: OrderMode,
) -> Option<OrderMode> {
    const MODES: [(OrderMode, &str, &str, &str); 2] = [
        (
            OrderMode::Parallel,
            "并行子任务",
            "子任务顺序：并行子任务",
            "并行子任务：所有子动作可同时执行",
        ),
        (
            OrderMode::Sequential,
            "顺序子任务",
            "子任务顺序：顺序子任务",
            "顺序子任务：仅首个未完成子动作可执行",
        ),
    ];
    let mut chosen = None;
    ui.row()
        .w_fill()
        .h(28)
        .p(2)
        .bg(palette.inspector_field_bg)
        .rounded(7)
        .items_center()
        .children(|ui| {
            for (idx, &(mode, label, aria, tip)) in MODES.iter().enumerate() {
                if idx > 0 {
                    ui.container(Style::default().w(1).h(14).bg(COLOR_TRANSPARENT));
                }
                if segment_text_button(
                    ui,
                    palette,
                    label,
                    aria,
                    tip,
                    mode == current,
                    false,
                    110.0,
                    24.0,
                ) {
                    chosen = Some(mode);
                }
            }
        });
    chosen
}

fn auto_complete_switch_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    active: bool,
    disabled: bool,
    subtitle: &str,
) -> bool {
    const TRACK_W: f32 = 30.0;
    const TRACK_H: f32 = 16.0;
    const KNOB_SIZE: f32 = 12.0;

    let aria_val = if disabled {
        "已禁用"
    } else if active {
        "已开启"
    } else {
        "已关闭"
    };
    let base_bg = if disabled {
        palette.inspector_pill_bg.alpha(0.65)
    } else if active {
        accent.alpha(0.10)
    } else {
        palette.inspector_pill_bg
    };
    let hover_bg = if disabled {
        base_bg
    } else if active {
        accent.alpha(0.15)
    } else {
        palette.inspector_seg_hover_bg
    };
    let pressed_bg = if disabled {
        base_bg
    } else if active {
        accent.alpha(0.20)
    } else {
        palette.inspector_seg_pressed_bg
    };
    let title_fg = if disabled {
        palette.text_muted
    } else {
        palette.text_primary
    };
    let sub_fg = if disabled {
        palette.status_on_hold.alpha(0.88)
    } else {
        palette.text_muted
    };

    let (switch_activated, card_resp) = ui
        .column()
        .w_fill()
        .min_w(0)
        .px(8)
        .py(7)
        .gap(5)
        .bg(base_bg)
        .hover(|s| s.bg(hover_bg))
        .active(|s| s.bg(pressed_bg))
        .rounded(6)
        .children_with_response(|ui| {
            // Header row: flexible wrapping title on the left + fixed-width switch on the right.
            let switch_activated = ui
                .row()
                .w_fill()
                .min_w(0)
                .justify_between()
                .items_center()
                .gap(12)
                .children(|ui| {
                    ui.column().w_fill().min_w(0).children(|ui| {
                        ui.text("完成最后一个动作时自动完成项目")
                            .w_fill()
                            .text_size(11.5)
                            .font_medium()
                            .text_color(title_fg);
                    });

                    let switch_resp =
                        focusable_button_canvas(ui, TRACK_W, TRACK_H, &[Key::Space, Key::Enter])
                            .aria_role(Role::Switch)
                            .aria_label("完成最后一个动作时自动完成项目")
                            .aria_value(aria_val)
                            .rounded(TRACK_H / 2.0)
                            .paint(|p| {
                                let track_color = if disabled {
                                    palette.inspector_seg_divider.alpha(0.55)
                                } else if active {
                                    accent
                                } else {
                                    palette.inspector_seg_divider
                                };
                                p.rounded(
                                    Rect::new(0.0, 0.0, TRACK_W, TRACK_H),
                                    TRACK_H / 2.0,
                                    track_color,
                                );
                                let knob_x = if active && !disabled {
                                    TRACK_W - KNOB_SIZE - 2.0
                                } else {
                                    2.0
                                };
                                let knob_color = if disabled {
                                    COLOR_WHITE.alpha(0.65)
                                } else {
                                    COLOR_WHITE
                                };
                                p.rounded(
                                    Rect::new(knob_x, 2.0, KNOB_SIZE, KNOB_SIZE),
                                    KNOB_SIZE / 2.0,
                                    knob_color,
                                );
                            });
                    if !disabled && switch_resp.hovered() {
                        ui.set_cursor(CursorIcon::Pointer);
                    }
                    ui.tooltip(&switch_resp, subtitle);
                    canvas_activated(ui, &switch_resp, disabled)
                });

            // Description row: full-width independent container below the header row so long
            // Simplified Chinese explanations wrap cleanly without colliding with the switch.
            ui.column().w_fill().min_w(0).children(|ui| {
                ui.text(subtitle)
                    .w_fill()
                    .text_size(10.0)
                    .text_color(sub_fg);
            });

            switch_activated
        });

    if !disabled && card_resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&card_resp, subtitle);
    switch_activated || (!disabled && card_resp.clicked())
}

#[allow(clippy::too_many_arguments)]
fn hierarchy_action_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    icon: IconName,
    label: &str,
    aria_label: &str,
    tooltip: &str,
    disabled: bool,
    primary: bool,
    accent: Color,
) -> bool {
    const HEIGHT: f32 = 27.0;
    let resp = focusable_button_canvas(ui, Sizing::FILL, HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if disabled { "禁用" } else { "可用" })
        .rounded(6)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { 118.0 };
            let h = if raw_h > 1.0 { raw_h } else { HEIGHT };
            let hovered = !disabled && p.response().hovered();
            let pressed = !disabled && p.response().pressed();
            let bg = if disabled {
                palette.inspector_pill_bg.alpha(0.65)
            } else if primary {
                if pressed {
                    accent.alpha(0.22)
                } else if hovered {
                    accent.alpha(0.16)
                } else {
                    accent.alpha(0.11)
                }
            } else if pressed {
                palette.inspector_seg_pressed_bg
            } else if hovered {
                palette.inspector_seg_hover_bg
            } else {
                palette.inspector_field_bg
            };
            p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, bg);

            let fg = if disabled {
                palette.toolbar_icon_muted
            } else if primary {
                accent
            } else {
                palette.text_primary
            };
            let font = if primary {
                Font::ui(11.0).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(11.0).weight(FontWeight::MEDIUM)
            };
            let tw = p.measure(font, label);
            let total_w = 12.0 + 4.0 + tw;
            let start_x = ((w - total_w) / 2.0).max(4.0);
            p.icon(icon, Rect::new(start_x, (h - 12.0) / 2.0, 12.0, 12.0), fg);
            p.text(
                font,
                (start_x + 16.0, ((h - 13.0) / 2.0).max(2.0)),
                label,
                fg,
            );
        });
    if resp.rect().w <= 0.0 {
        ui.request_repaint();
    }
    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, disabled)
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
fn segment_text_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    text: &str,
    aria_label: &str,
    tooltip: &str,
    active: bool,
    disabled: bool,
    fallback_w: f32,
    height: f32,
) -> bool {
    let resp = focusable_button_canvas(ui, Sizing::FILL, height, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if active { "已选中" } else { text })
        .rounded(5)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { fallback_w };
            let h = if raw_h > 1.0 { raw_h } else { height };
            let hovered = !disabled && p.response().hovered();
            let pressed = !disabled && p.response().pressed();
            if active {
                p.rounded(
                    Rect::new(0.0, 0.0, w, h),
                    5.0,
                    palette.inspector_seg_active_bg,
                );
            } else if pressed {
                p.rounded(
                    Rect::new(0.0, 0.0, w, h),
                    5.0,
                    palette.inspector_seg_pressed_bg,
                );
            } else if hovered {
                p.rounded(
                    Rect::new(0.0, 0.0, w, h),
                    5.0,
                    palette.inspector_seg_hover_bg,
                );
            }

            let fg = if disabled {
                palette.toolbar_icon_muted
            } else if active {
                palette.inspector_seg_active_fg
            } else {
                palette.text_primary
            };
            let font = if active {
                Font::ui(11.0).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(11.0).weight(FontWeight::MEDIUM)
            };
            let tw = p.measure(font, text);
            let tx = ((w - tw) / 2.0).max(2.0);
            let ty = ((h - 13.0) / 2.0).max(2.0);
            p.text(font, (tx, ty), text, fg);
        });
    if resp.rect().w <= 0.0 {
        ui.request_repaint();
    }
    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, disabled)
}

#[cfg(test)]
mod tests {
    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{App, Context, Locale, Offscreen, Theme, Ui};
    use fovea_core::{OrderMode, ProjectType, normalize_defer_at};

    use super::{
        AvailabilityBadgeKind, DUE_SOON_MAX_DAYS, DUE_SOON_MIN_DAYS, DisplayOptionsState,
        DisplayPanelAction, ProjectExecutionAction, ProjectExecutionState, SubtaskControlAction,
        SubtaskControlState, ViewAvailabilityFilter, format_availability_badge_label,
        parse_due_soon_days_input, render_availability_badge, render_display_options_panel,
        render_project_execution_card, render_subtask_control_bar,
    };

    struct DisplaySuiteHarness {
        display: DisplayOptionsState,
        project_exec: ProjectExecutionState,
        subtasks: SubtaskControlState,
        badges: Vec<AvailabilityBadgeKind>,
        display_actions: Vec<DisplayPanelAction>,
        project_actions: Vec<ProjectExecutionAction>,
        subtask_actions: Vec<SubtaskControlAction>,
    }

    impl App for DisplaySuiteHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            ui.column().w(340).p(12).gap(10).children(|ui| {
                self.display_actions
                    .extend(render_display_options_panel(ui, &mut self.display));
                self.project_actions
                    .extend(render_project_execution_card(ui, &mut self.project_exec));
                self.subtask_actions
                    .extend(render_subtask_control_bar(ui, &mut self.subtasks));
                ui.flow().w_fill().gap(6).children(|ui| {
                    for badge in &self.badges {
                        let _ = render_availability_badge(ui, badge, false);
                    }
                });
            });
        }
    }

    fn new_headless_context(theme: Theme) -> Context {
        let mut ctx = Context::new(theme);
        ctx.set_locale(Locale::zh_cn());
        ctx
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

    fn settle_frames(ctx: &mut Context, target: &mut Offscreen, app: &mut DisplaySuiteHarness) {
        ctx.input.pointer = None;
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.input.down = false;
        for _ in 0..2 {
            assert!(ctx.frame(target, app).drawn);
        }
    }

    fn click_node(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut DisplaySuiteHarness,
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

    fn default_harness() -> DisplaySuiteHarness {
        DisplaySuiteHarness {
            display: DisplayOptionsState::default(),
            project_exec: ProjectExecutionState::default(),
            subtasks: SubtaskControlState {
                order_mode: OrderMode::Parallel,
                child_count: 2,
                can_indent: true,
                can_outdent: true,
            },
            badges: vec![
                AvailabilityBadgeKind::NextAction,
                AvailabilityBadgeKind::deferred_from_schedule(
                    &normalize_defer_at("2026-12-08").expect("valid defer date"),
                ),
                AvailabilityBadgeKind::WaitingOnPreceding,
                AvailabilityBadgeKind::ProjectOnHold,
                AvailabilityBadgeKind::ActionGroupContainer {
                    remaining_children: 3,
                },
            ],
            display_actions: Vec::new(),
            project_actions: Vec::new(),
            subtask_actions: Vec::new(),
        }
    }

    #[test]
    fn view_filter_wire_roundtrip_and_due_soon_validation() {
        for filter in ViewAvailabilityFilter::ALL {
            assert_eq!(
                ViewAvailabilityFilter::from_str_loose(filter.as_str()),
                Some(filter)
            );
        }
        assert_eq!(parse_due_soon_days_input("1").unwrap(), DUE_SOON_MIN_DAYS);
        assert_eq!(parse_due_soon_days_input("365").unwrap(), DUE_SOON_MAX_DAYS);
        assert!(parse_due_soon_days_input("0").is_err());
        assert!(parse_due_soon_days_input("366").is_err());
        assert!(parse_due_soon_days_input("abc").is_err());
    }

    #[test]
    fn availability_badge_labels_match_spec_semantics() {
        let deferred = AvailabilityBadgeKind::deferred_from_schedule(
            &normalize_defer_at("2026-05-09").expect("valid defer"),
        );
        assert_eq!(
            format_availability_badge_label(&AvailabilityBadgeKind::NextAction),
            "下一步"
        );
        assert_eq!(format_availability_badge_label(&deferred), "推迟至 05/09");
        assert_eq!(
            format_availability_badge_label(&AvailabilityBadgeKind::WaitingOnPreceding),
            "等待前序动作"
        );
        assert_eq!(
            format_availability_badge_label(&AvailabilityBadgeKind::ProjectOnHold),
            "项目已搁置"
        );
        assert_eq!(
            format_availability_badge_label(&AvailabilityBadgeKind::ActionGroupContainer {
                remaining_children: 4
            }),
            "行动组 · 4 项"
        );
    }

    #[test]
    fn project_execution_single_actions_disables_effective_auto_complete() {
        let mut state = ProjectExecutionState {
            project_type: ProjectType::Sequential,
            completed_by_children: true,
        };
        assert!(state.effective_auto_complete());
        assert!(!state.auto_complete_disabled());

        state.project_type = ProjectType::SingleActions;
        assert!(!state.effective_auto_complete());
        assert!(state.auto_complete_disabled());
    }

    #[test]
    fn offscreen_display_popover_switches_view_filter_and_due_soon_presets() {
        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(400.0, 960.0, 1.0).expect("offscreen init");
        let mut app = default_harness();
        settle_frames(&mut ctx, &mut target, &mut app);

        assert_eq!(app.display.filter, ViewAvailabilityFilter::Remaining);
        assert_eq!(app.display.due_soon_days, 2);

        // 0. Switch filter to `仅下一步`
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "显示过滤：仅下一步",
        );
        assert_eq!(app.display.filter, ViewAvailabilityFilter::NextOnly);
        assert_eq!(
            app.display_actions.last(),
            Some(&DisplayPanelAction::SetViewFilter(
                ViewAvailabilityFilter::NextOnly
            ))
        );

        // 1. Switch filter to `仅可执行`
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "显示过滤：仅可执行",
        );
        assert_eq!(app.display.filter, ViewAvailabilityFilter::Available);
        assert_eq!(
            app.display_actions.last(),
            Some(&DisplayPanelAction::SetViewFilter(
                ViewAvailabilityFilter::Available
            ))
        );

        // 2. Switch filter to `全部`
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "显示过滤：全部",
        );
        assert_eq!(app.display.filter, ViewAvailabilityFilter::All);
        assert_eq!(
            app.display_actions.last(),
            Some(&DisplayPanelAction::SetViewFilter(
                ViewAvailabilityFilter::All
            ))
        );

        // 3. Click due-soon preset `7 天`
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "即将到期预设：7 天",
        );
        assert_eq!(app.display.due_soon_days, 7);
        assert_eq!(app.display.due_soon_text, "7");
        assert_eq!(
            app.display_actions.last(),
            Some(&DisplayPanelAction::SetDueSoonDays(7))
        );

        // 4. Increment custom due-soon days via `+` stepper -> 8 days
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "增加即将到期天数",
        );
        assert_eq!(app.display.due_soon_days, 8);
        assert_eq!(
            app.display_actions.last(),
            Some(&DisplayPanelAction::SetDueSoonDays(8))
        );
    }

    #[test]
    fn offscreen_project_type_and_auto_complete_coupling_disables_single_actions() {
        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(400.0, 960.0, 1.0).expect("offscreen init");
        let mut app = default_harness();
        settle_frames(&mut ctx, &mut target, &mut app);

        // 1. Switch to Sequential project
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "项目类型：顺序项目",
        );
        assert_eq!(app.project_exec.project_type, ProjectType::Sequential);
        assert_eq!(
            app.project_actions.last(),
            Some(&ProjectExecutionAction::SetProjectType(
                ProjectType::Sequential
            ))
        );

        // 2. Enable auto-complete while Sequential
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Switch,
            "完成最后一个动作时自动完成项目",
        );
        assert!(app.project_exec.completed_by_children);
        assert_eq!(
            find_node_value(&ctx, Role::Switch, "完成最后一个动作时自动完成项目").as_deref(),
            Some("已开启")
        );
        assert_eq!(
            app.project_actions.last(),
            Some(&ProjectExecutionAction::SetCompletedByChildren(true))
        );

        // 3. Switch to SingleActions -> auto-complete switch becomes disabled & ignores clicks
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "项目类型：单项列表",
        );
        assert_eq!(app.project_exec.project_type, ProjectType::SingleActions);
        assert_eq!(
            find_node_value(&ctx, Role::Switch, "完成最后一个动作时自动完成项目").as_deref(),
            Some("已禁用")
        );

        let action_count_before = app.project_actions.len();
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Switch,
            "完成最后一个动作时自动完成项目",
        );
        assert_eq!(
            app.project_actions.len(),
            action_count_before,
            "clicking disabled auto-complete switch in SingleActions must emit no action"
        );
    }

    #[test]
    fn offscreen_subtask_control_bar_and_availability_badges_render_and_trigger() {
        let mut ctx = new_headless_context(Theme::dark());
        let mut target = Offscreen::new(400.0, 960.0, 1.0).expect("offscreen init");
        let mut app = default_harness();
        settle_frames(&mut ctx, &mut target, &mut app);

        // Verify all availability & blocking badges render clearly
        assert!(has_label_text(&ctx, "下一步"));
        assert!(has_label_text(&ctx, "推迟至 12/08"));
        assert!(has_label_text(&ctx, "等待前序动作"));
        assert!(has_label_text(&ctx, "项目已搁置"));
        assert!(has_label_text(&ctx, "行动组 · 3 项"));

        // Switch subtask order mode to Sequential
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "子任务顺序：顺序子任务",
        );
        assert_eq!(app.subtasks.order_mode, OrderMode::Sequential);
        assert!(
            app.subtask_actions
                .contains(&SubtaskControlAction::SetOrderMode(OrderMode::Sequential))
        );

        // Click `+ 添加子动作`, `缩进为子动作`, and `提升层级`
        click_node(&mut ctx, &mut target, &mut app, Role::Button, "添加子动作");
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "缩进为子动作",
        );
        click_node(&mut ctx, &mut target, &mut app, Role::Button, "提升层级");
        assert!(
            app.subtask_actions
                .contains(&SubtaskControlAction::AddSubtask)
        );
        assert!(
            app.subtask_actions
                .contains(&SubtaskControlAction::IndentTask)
        );
        assert!(
            app.subtask_actions
                .contains(&SubtaskControlAction::OutdentTask)
        );

        // Verify disabled indent/outdent buttons emit no action
        app.subtasks.can_indent = false;
        app.subtasks.can_outdent = false;
        settle_frames(&mut ctx, &mut target, &mut app);
        let actions_before = app.subtask_actions.len();
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "缩进为子动作",
        );
        click_node(&mut ctx, &mut target, &mut app, Role::Button, "提升层级");
        assert_eq!(app.subtask_actions.len(), actions_before);
    }

    #[test]
    fn offscreen_custom_due_soon_input_commits_valid_and_rejects_invalid() {
        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(400.0, 960.0, 1.0).expect("offscreen init");
        let mut app = default_harness();
        settle_frames(&mut ctx, &mut target, &mut app);

        let input_bounds = find_node_bounds(&ctx, Role::TextInput, "即将到期自定义天数")
            .expect("due soon custom text input should exist");
        let center = (
            ((input_bounds.x0 + input_bounds.x1) / 2.0) as f32,
            ((input_bounds.y0 + input_bounds.y1) / 2.0) as f32,
        );
        ctx.input.pointer = Some(center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Enter valid custom days "10" and press Enter
        ctx.input.pointer = None;
        ctx.input.keys.push(cpui::Key::SelectAll);
        ctx.input.keys.push(cpui::Key::Backspace);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.text.push_str("10");
        ctx.input.keys.push(cpui::Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        settle_frames(&mut ctx, &mut target, &mut app);

        assert_eq!(app.display.due_soon_days, 10);
        assert_eq!(app.display.due_soon_text, "10");
        assert_eq!(
            app.display_actions.last(),
            Some(&DisplayPanelAction::SetDueSoonDays(10))
        );

        // Enter out-of-range "999" and submit -> reverts to 10 and reports validation error
        ctx.input.keys.push(cpui::Key::SelectAll);
        ctx.input.keys.push(cpui::Key::Backspace);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.text.push_str("999");
        ctx.input.keys.push(cpui::Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        settle_frames(&mut ctx, &mut target, &mut app);

        assert_eq!(app.display.due_soon_days, 10);
        assert_eq!(app.display.due_soon_text, "10");
        assert!(matches!(
            app.display_actions.last(),
            Some(DisplayPanelAction::ReportValidationError(_))
        ));
    }

    #[test]
    fn display_options_sync_respects_focus_and_clamps_bounds() {
        let mut state = DisplayOptionsState::new(ViewAvailabilityFilter::Available, 0);
        assert_eq!(state.due_soon_days, DUE_SOON_MIN_DAYS);
        assert_eq!(state.due_soon_text, "1");

        state.due_soon_was_focused = true;
        state.due_soon_text = "21".to_string();
        state.sync_from(ViewAvailabilityFilter::All, 500);
        assert_eq!(state.filter, ViewAvailabilityFilter::All);
        assert_eq!(state.due_soon_days, DUE_SOON_MAX_DAYS);
        assert_eq!(state.due_soon_text, "21");

        state.due_soon_was_focused = false;
        state.sync_from(ViewAvailabilityFilter::Remaining, 3);
        assert_eq!(state.due_soon_days, 3);
        assert_eq!(state.due_soon_text, "3");
    }

    #[test]
    fn offscreen_narrow_inspector_150_dpi_project_card_auto_complete_no_overlap_and_toggles() {
        struct NarrowProjectCardHarness {
            width: f32,
            state: ProjectExecutionState,
            actions: Vec<ProjectExecutionAction>,
        }

        impl App for NarrowProjectCardHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.column().w(self.width).p(10).gap(8).children(|ui| {
                    self.actions
                        .extend(render_project_execution_card(ui, &mut self.state));
                });
            }
        }

        fn find_label_bounds(ctx: &Context, text: &str) -> Option<AccessRect> {
            let tree = ctx.accessibility();
            tree.nodes
                .iter()
                .find(|(_, node)| node.role() == Role::Label && node.value() == Some(text))
                .and_then(|(_, node)| node.bounds())
        }

        fn settle_narrow(
            ctx: &mut Context,
            target: &mut Offscreen,
            app: &mut NarrowProjectCardHarness,
        ) {
            ctx.input.pointer = None;
            ctx.input.pressed = false;
            ctx.input.released = false;
            ctx.input.down = false;
            for _ in 0..2 {
                assert!(ctx.frame(target, app).drawn);
            }
        }

        fn click_switch(
            ctx: &mut Context,
            target: &mut Offscreen,
            app: &mut NarrowProjectCardHarness,
        ) {
            let bounds = find_node_bounds(ctx, Role::Switch, "完成最后一个动作时自动完成项目")
                .expect("auto-complete switch must exist");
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
            settle_narrow(ctx, target, app);
        }

        fn assert_auto_complete_geometry(ctx: &Context, container_width: f64, subtitle: &str) {
            let title_bounds = find_label_bounds(ctx, "完成最后一个动作时自动完成项目")
                .expect("auto-complete title label must render");
            let switch_bounds =
                find_node_bounds(ctx, Role::Switch, "完成最后一个动作时自动完成项目")
                    .expect("auto-complete switch must render");
            let desc_bounds = find_label_bounds(ctx, subtitle)
                .unwrap_or_else(|| panic!("expected description label '{subtitle}' to render"));

            let switch_w = switch_bounds.x1 - switch_bounds.x0;
            assert!(
                switch_w >= 29.0,
                "switch must keep its fixed 30px width without shrinking, got {switch_w}"
            );
            assert!(
                switch_bounds.x1 <= container_width + 0.5,
                "switch right edge ({}) must stay inside narrow inspector ({container_width})",
                switch_bounds.x1
            );
            assert!(
                title_bounds.x1 <= switch_bounds.x0 + 0.5,
                "header title right ({}) must not overlap right-hand switch left ({})",
                title_bounds.x1,
                switch_bounds.x0
            );
            assert!(
                desc_bounds.y0 >= title_bounds.y1 - 0.5,
                "description top ({}) must be below header title bottom ({})",
                desc_bounds.y0,
                title_bounds.y1
            );
            assert!(
                desc_bounds.y0 >= switch_bounds.y1 - 0.5,
                "description top ({}) must be below switch bottom ({}) so switch never covers text",
                desc_bounds.y0,
                switch_bounds.y1
            );
            assert!(
                desc_bounds.x1 <= container_width + 0.5,
                "description right edge ({}) must wrap within inspector width ({container_width})",
                desc_bounds.x1
            );
        }

        for width in [260.0_f32, 280.0_f32] {
            let mut ctx = new_headless_context(Theme::light());
            // Simulate 150% DPI scaling (`scale_factor = 1.5`) at narrow inspector widths.
            let mut target = Offscreen::new(width, 420.0, 1.5).expect("150% DPI offscreen init");
            let mut app = NarrowProjectCardHarness {
                width,
                state: ProjectExecutionState {
                    project_type: ProjectType::Parallel,
                    completed_by_children: false,
                },
                actions: Vec::new(),
            };
            settle_narrow(&mut ctx, &mut target, &mut app);

            // OFF state: long description wraps cleanly below the switch with zero overlap.
            assert_eq!(
                find_node_value(&ctx, Role::Switch, "完成最后一个动作时自动完成项目").as_deref(),
                Some("已关闭")
            );
            assert_auto_complete_geometry(
                &ctx,
                f64::from(width),
                "所有动作完成后仍保留项目进行中，待回顾时手动收尾",
            );

            // Click switch -> ON state toggles cleanly and remains geometrically overlap-free.
            click_switch(&mut ctx, &mut target, &mut app);
            assert!(app.state.completed_by_children);
            assert_eq!(
                app.actions.last(),
                Some(&ProjectExecutionAction::SetCompletedByChildren(true))
            );
            assert_eq!(
                find_node_value(&ctx, Role::Switch, "完成最后一个动作时自动完成项目").as_deref(),
                Some("已开启")
            );
            assert_auto_complete_geometry(
                &ctx,
                f64::from(width),
                "最后一个动作完成后，项目将自动标记为已完成",
            );

            // Click switch again -> returns to OFF state cleanly.
            click_switch(&mut ctx, &mut target, &mut app);
            assert!(!app.state.completed_by_children);
            assert_eq!(
                app.actions.last(),
                Some(&ProjectExecutionAction::SetCompletedByChildren(false))
            );
            assert_auto_complete_geometry(
                &ctx,
                f64::from(width),
                "所有动作完成后仍保留项目进行中，待回顾时手动收尾",
            );
        }
    }
}
