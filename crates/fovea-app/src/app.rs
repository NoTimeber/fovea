//! CPUI immediate-mode application state and 3-pane Simplified Chinese desktop shell.

use std::path::Path;

use cpui::{App, IconName, Key, Response, Style, Ui};
use fovea_core::{CoreResult, Storage, WorkspaceCounts};

use crate::error::AppResult;
use crate::views::{AppCommand, BuiltInView};

/// Logical pixel width of CPUI's resizable divider handle (`HANDLE` in `cpui::ui::resizable`).
const DIVIDER_WIDTH: f32 = 5.0;

const SIDEBAR_DEFAULT_WIDTH: f32 = 236.0;
const SIDEBAR_MIN_WIDTH: f32 = 190.0;
const SIDEBAR_MAX_WIDTH: f32 = 320.0;

const STAGE_MIN_WIDTH: f32 = 260.0;

const INSPECTOR_DEFAULT_WIDTH: f32 = 320.0;
const INSPECTOR_MIN_WIDTH: f32 = 260.0;

struct RuleNote {
    icon: IconName,
    title: &'static str,
    detail: &'static str,
}

const SCHEDULING_RULES: [RuleNote; 3] = [
    RuleNote {
        icon: IconName::Clock,
        title: "推迟日期（v0.1 仅存储）",
        detail: "v0.1 支持录入与保存推迟日期（defer_at），暂不做可用性过滤；到期前自动隐藏将于 v0.2 接入状态引擎。",
    },
    RuleNote {
        icon: IconName::Layers,
        title: "项目 / 父任务向下继承",
        detail: "沿「所属项目 → 祖先父任务 → 任务自身」计算有效属性：有效推迟取较晚者、有效截止取较早者、有效旗标按逻辑或传导。",
    },
    RuleNote {
        icon: IconName::Calendar,
        title: "本地浮动时间与默认时刻",
        detail: "计划排期（defer_at / due_at）采用本地浮动时间，跨时区不漂移；仅设日期不设时刻时，推迟默认 00:00，截止默认 23:59。",
    },
];

/// Main CPUI application holding Fovea's in-process SQLite storage and desktop shell state.
pub struct FoveaApp {
    storage: Storage,
    active_view: BuiltInView,
    counts: WorkspaceCounts,
    journal_mode: String,
    last_error: Option<String>,
    quick_capture_draft: String,
    quick_capture_notice: Option<String>,
    sidebar_width: f32,
    inspector_width: f32,
}

impl FoveaApp {
    /// Opens a file-backed SQLite WAL database at `path` (creating parent directories if needed)
    /// and initializes [`FoveaApp`] with live workspace counts.
    ///
    /// Before opening or creating `path`, verifies that no orphaned `-wal` / `-shm` sidecars exist
    /// alongside a missing main database file.
    pub fn open(path: impl AsRef<Path>) -> AppResult<Self> {
        let path = path.as_ref();
        let _ = crate::probe_target_database_without_orphan_sidecars(path)?;
        let storage = Storage::open(path)?;
        Ok(Self::with_storage(storage)?)
    }

    /// Creates [`FoveaApp`] directly from an already-opened [`Storage`] handle.
    ///
    /// Intended for headless `cpui::Offscreen` tests using [`Storage::open_in_memory`].
    pub fn with_storage(storage: Storage) -> CoreResult<Self> {
        let counts = storage.get_workspace_counts()?;
        let journal_mode = storage.journal_mode()?.to_ascii_uppercase();
        Ok(Self {
            storage,
            active_view: BuiltInView::Inbox,
            counts,
            journal_mode,
            last_error: None,
            quick_capture_draft: String::new(),
            quick_capture_notice: None,
            sidebar_width: SIDEBAR_DEFAULT_WIDTH,
            inspector_width: INSPECTOR_DEFAULT_WIDTH,
        })
    }

    /// Returns the currently selected built-in navigation view.
    pub const fn active_view(&self) -> BuiltInView {
        self.active_view
    }

    /// Switches the active built-in navigation view.
    pub fn set_active_view(&mut self, view: BuiltInView) {
        self.active_view = view;
    }

    /// Returns the latest synchronized workspace navigation counts.
    pub const fn counts(&self) -> &WorkspaceCounts {
        &self.counts
    }

    /// Returns the uppercase SQLite journal mode reported by the open storage (e.g. `"WAL"`).
    pub fn journal_mode(&self) -> &str {
        &self.journal_mode
    }

    /// Returns the current text inside the quick-capture draft input.
    pub fn quick_capture_draft(&self) -> &str {
        &self.quick_capture_draft
    }

    /// Returns a shared reference to the underlying [`Storage`].
    pub fn storage(&self) -> &Storage {
        &self.storage
    }

    /// Returns a mutable reference to the underlying [`Storage`].
    pub fn storage_mut(&mut self) -> &mut Storage {
        &mut self.storage
    }

    /// Re-queries [`WorkspaceCounts`] and SQLite `journal_mode` from [`Storage`].
    pub fn refresh(&mut self) -> CoreResult<()> {
        match self.load_workspace_snapshot() {
            Ok(()) => {
                self.last_error = None;
                Ok(())
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
                Err(err)
            }
        }
    }

    fn load_workspace_snapshot(&mut self) -> CoreResult<()> {
        self.counts = self.storage.get_workspace_counts()?;
        self.journal_mode = self.storage.journal_mode()?.to_ascii_uppercase();
        Ok(())
    }

    fn handle_commands(&mut self, ui: &Ui<'_>) -> bool {
        let mut view_switched = false;
        if ui.action(AppCommand::ViewInbox) {
            self.active_view = BuiltInView::Inbox;
            view_switched = true;
        } else if ui.action(AppCommand::ViewProjects) {
            self.active_view = BuiltInView::Projects;
            view_switched = true;
        } else if ui.action(AppCommand::ViewTags) {
            self.active_view = BuiltInView::Tags;
            view_switched = true;
        } else if ui.action(AppCommand::ViewFlagged) {
            self.active_view = BuiltInView::Flagged;
            view_switched = true;
        } else if ui.action(AppCommand::PrevView) {
            self.active_view = self.active_view.prev();
            view_switched = true;
        } else if ui.action(AppCommand::NextView) {
            self.active_view = self.active_view.next();
            view_switched = true;
        }

        if ui.action(AppCommand::Refresh) {
            let _ = self.refresh();
        }

        view_switched
    }

    fn handle_quick_capture_submit(&mut self) {
        let trimmed = self.quick_capture_draft.trim();
        if trimmed.is_empty() {
            self.quick_capture_notice = Some(
                "快速收集栏已就位（F-01 占位），输入标题并按回车可预览收集确认流程。".to_string(),
            );
            return;
        }
        self.quick_capture_notice = Some(format!(
            "已暂存快速收集草稿「{trimmed}」（F-01 占位，下一阶段接入 SQLite 持久化写入）。"
        ));
        self.quick_capture_draft.clear();
    }

    fn render_sidebar(&mut self, ui: &mut Ui<'_>, view_switched_by_command: bool) {
        let t = ui.theme();
        ui.column().fill().bg(t.muted).p(12).gap(10).children(|ui| {
            // Brand header
            ui.row()
                .w_fill()
                .px(6)
                .py(4)
                .gap(8)
                .items_center()
                .children(|ui| {
                    ui.icon(IconName::Locate).size(18).text_color(t.accent);
                    ui.heading("Fovea");
                    ui.spacer();
                    ui.badge("v0.1").primary();
                });

            // Built-in navigation views (F-50)
            ui.column().w_fill().gap(2).children(|ui| {
                ui.sidebar_label("内置视图");
                let mut focused_idx: Option<usize> = None;
                let mut item_responses: Vec<Response> = Vec::with_capacity(BuiltInView::ALL.len());
                for (idx, &view) in BuiltInView::all().iter().enumerate() {
                    let shortcut = ui.key_for(view.command());
                    let count = view.count(&self.counts);
                    let response = ui
                        .sidebar_item(&mut self.active_view, view, view.label())
                        .icon(view.icon())
                        .badge(count)
                        .when_some(shortcut, |item, key| {
                            item.tooltip(format_args!("{} ({key})", view.label()))
                        })
                        .response();
                    if response.focused() {
                        focused_idx = Some(idx);
                    }
                    item_responses.push(response);
                }

                // When a sidebar item has keyboard focus (never while TextInput is focused),
                // support Up/Down/Home/End navigation across views, while avoiding double-stepping
                // if Alt+Up/Alt+Down already switched the view via `handle_commands`.
                if let Some(idx) = focused_idx {
                    if view_switched_by_command {
                        let active_idx = self.active_view.index();
                        if active_idx != idx {
                            ui.focus(&item_responses[active_idx]);
                        }
                    } else {
                        let target_idx = if ui.key_pressed_on(&item_responses[idx], Key::Down) {
                            Some((idx + 1) % BuiltInView::ALL.len())
                        } else if ui.key_pressed_on(&item_responses[idx], Key::Up) {
                            Some((idx + BuiltInView::ALL.len() - 1) % BuiltInView::ALL.len())
                        } else if ui.key_pressed_on(&item_responses[idx], Key::Home) {
                            Some(0)
                        } else if ui.key_pressed_on(&item_responses[idx], Key::End) {
                            Some(BuiltInView::ALL.len() - 1)
                        } else {
                            None
                        };
                        if let Some(target_idx) = target_idx {
                            self.active_view = BuiltInView::ALL[target_idx];
                            ui.focus(&item_responses[target_idx]);
                        }
                    }
                }
            });

            // Compact shortcut legend
            if let (Some(first), Some(last)) = (
                ui.key_for(AppCommand::ViewInbox),
                ui.key_for(AppCommand::ViewFlagged),
            ) {
                ui.row()
                    .w_fill()
                    .px(8)
                    .pt(4)
                    .gap(6)
                    .items_center()
                    .children(|ui| {
                        ui.text("视图切换").text_sm().muted();
                        ui.spacer();
                        ui.kbd(first);
                        ui.text("~").text_sm().muted();
                        ui.kbd(last);
                    });
            }

            ui.spacer();
            ui.separator();

            // Storage status & manual refresh footer
            ui.column().w_fill().px(4).pt(4).gap(8).children(|ui| {
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    ui.icon(IconName::Database).size(14).text_color(t.success);
                    ui.text(format_args!(
                        "SQLite {} · Schema v{}",
                        self.journal_mode, self.counts.schema_version
                    ))
                    .text_sm()
                    .mono()
                    .muted()
                    .truncate();
                });

                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    ui.button("刷新计数")
                        .icon(IconName::Refresh)
                        .outline()
                        .small()
                        .w_fill()
                        .action(AppCommand::Refresh);
                    if let Some(key) = ui.key_for(AppCommand::Refresh) {
                        ui.kbd(key);
                    }
                });
            });
        });
    }

    fn render_stage_and_inspector(&mut self, ui: &mut Ui<'_>, available_width: f32) {
        let max_stage = compute_stage_max_width(available_width);
        let initial_stage_width = compute_stage_width(available_width, self.inspector_width);
        let mut stage_width = initial_stage_width;
        // `cpui::Resizable` enforces symmetric minimum widths (`min` on both first and second
        // panes, with `limit = max.min(extent - HANDLE - min).max(min)`). Because
        // `STAGE_MIN_WIDTH == INSPECTOR_MIN_WIDTH`, the draggable stage range
        // `[STAGE_MIN_WIDTH, max_stage]` is the exact dual of the inspector range
        // `[INSPECTOR_MIN_WIDTH, compute_inspector_max_width(available_width)]`, ensuring zero
        // snap-back jump on pointer release even on widescreen displays.
        ui.resizable(&mut stage_width)
            .min(STAGE_MIN_WIDTH)
            .max(max_stage)
            .first(|ui| {
                let live_stage_width = ui.available_width();
                self.render_stage(ui, live_stage_width);
            })
            .second(|ui| self.render_inspector(ui));

        if (stage_width - initial_stage_width).abs() > f32::EPSILON
            && available_width >= STAGE_MIN_WIDTH + DIVIDER_WIDTH + INSPECTOR_MIN_WIDTH
        {
            let max_inspector = compute_inspector_max_width(available_width);
            self.inspector_width = (available_width - DIVIDER_WIDTH - stage_width)
                .clamp(INSPECTOR_MIN_WIDTH, max_inspector);
        }
    }

    fn render_stage(&mut self, ui: &mut Ui<'_>, stage_width: f32) {
        let t = ui.theme();
        let view = self.active_view;
        let active_count = view.count(&self.counts);

        ui.column().fill().bg(t.background).children(|ui| {
            // Stage header (pinned at top)
            ui.column()
                .w_fill()
                .px(24)
                .pt(18)
                .pb(14)
                .gap(6)
                .children(|ui| {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        ui.icon(view.icon()).size(22).text_color(t.accent);
                        ui.title(view.label());
                        ui.badge(active_count).primary();
                        ui.spacer();
                        if let Some(key) = ui.key_for(view.command()) {
                            ui.kbd(key);
                        }
                    });
                    ui.text(view.subtitle()).text_sm().muted();
                });

            ui.separator();

            // Vertically scrollable stage body so minimum windows (840x560) with long
            // quick-capture notices or narrow stage widths scroll cleanly without clipping
            // action buttons or pushing the footer out of the viewport.
            ui.scroll().fill().children(|ui| {
                // Quick-capture bar (F-01 placeholder, ready for native CJK IME input testing)
                ui.column().w_fill().px(24).py(14).gap(8).children(|ui| {
                    let submitted = ui.row().w_fill().gap(8).items_center().children(|ui| {
                        let submitted = ui
                            .text_input(&mut self.quick_capture_draft)
                            .icon(IconName::Plus)
                            .placeholder("快速收集到收件箱… 支持中文输入法，回车预览占位")
                            .clearable()
                            .aria_label("快速收集任务标题")
                            .submitted();
                        ui.badge("F-01 占位");
                        ui.kbd("Enter").tooltip("按回车提交快速收集草稿");
                        submitted
                    });

                    if submitted {
                        self.handle_quick_capture_submit();
                    }

                    if let Some(notice) = &self.quick_capture_notice {
                        ui.alert(notice).primary();
                    }

                    if let Some(err) = &self.last_error {
                        ui.alert(err).danger().title("数据读取异常");
                    }
                });

                ui.separator();

                // Main empty stage area
                ui.empty(view.empty_title())
                    .icon(view.icon())
                    .description(view.empty_description())
                    .children(|ui| {
                        ui.button("同步工作区数据")
                            .icon(IconName::Refresh)
                            .outline()
                            .small()
                            .action(AppCommand::Refresh);
                    });
            });

            // Footer keyboard hint bar (pinned at bottom; wraps onto multiple lines on narrow windows)
            ui.separator();
            ui.flow()
                .w_fill()
                .px(24)
                .py(8)
                .gap_x(12)
                .gap_y(6)
                .items_center()
                .bg(t.background.mix(t.muted, 0.45))
                .children(|ui| {
                    ui.text("快捷键").text_sm().muted();
                    if let Some(key) = ui.key_for(AppCommand::ViewInbox) {
                        ui.row().gap(4).items_center().children(|ui| {
                            ui.kbd(key);
                            ui.text("收件箱").text_sm().muted();
                        });
                    }
                    if let Some(key) = ui.key_for(AppCommand::ViewProjects) {
                        ui.row().gap(4).items_center().children(|ui| {
                            ui.kbd(key);
                            ui.text("项目").text_sm().muted();
                        });
                    }
                    if let Some(key) = ui.key_for(AppCommand::Refresh) {
                        ui.row().gap(4).items_center().children(|ui| {
                            ui.kbd(key);
                            ui.text("刷新").text_sm().muted();
                        });
                    }
                    if stage_width >= 520.0 {
                        ui.spacer();
                    }
                    ui.text(format_args!("当前视图：{}", view.label()))
                        .text_sm()
                        .muted();
                });
        });
    }

    fn render_inspector(&self, ui: &mut Ui<'_>) {
        let t = ui.theme();
        let pane_bg = t.surface.mix(t.muted, 0.35);

        ui.column().fill().bg(pane_bg).children(|ui| {
            // Inspector header
            ui.row()
                .w_fill()
                .px(18)
                .py(16)
                .gap(8)
                .items_center()
                .children(|ui| {
                    ui.icon(IconName::PanelRight)
                        .size(16)
                        .text_color(t.muted_foreground);
                    ui.heading("检查器");
                    ui.spacer();
                    ui.badge("v0.1").primary();
                });

            ui.separator();

            ui.scroll().fill().children(|ui| {
                ui.column().w_fill().p(16).gap(14).children(|ui| {
                    // Unselected empty-state card
                    ui.card().children(|ui| {
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.icon(IconName::SquareCheck)
                                .size(16)
                                .text_color(t.accent);
                            ui.text("未选中任务").font_semibold();
                        });
                        ui.text(
                            "在中间任务工作台选中任务或项目后，可在此编辑标题、备注、归属项目、标签、推迟日期、截止日期、旗标与预计时长。",
                        )
                        .text_sm()
                        .muted();
                    });

                    // Locked-in scheduling and inheritance rules
                    ui.column().w_fill().gap(8).children(|ui| {
                        ui.text("已拍板排期与继承规则")
                            .text_sm()
                            .font_semibold()
                            .muted();
                        for rule in &SCHEDULING_RULES {
                            let card_style = Style::column()
                                .w_fill()
                                .p(12)
                                .gap(6)
                                .bg(t.surface)
                                .border(1, t.border)
                                .rounded(t.radius);
                            ui.container(card_style).children(|ui| {
                                ui.row().w_fill().gap(6).items_center().children(|ui| {
                                    ui.icon(rule.icon).size(14).text_color(t.accent);
                                    ui.text(rule.title).text_sm().font_semibold();
                                });
                                ui.text(rule.detail).text_sm().muted();
                            });
                        }
                    });

                    // Engine diagnostics summary
                    ui.column()
                        .w_fill()
                        .p(12)
                        .gap(6)
                        .bg(t.surface)
                        .bordered()
                        .rounded_md()
                        .children(|ui| {
                            ui.text("运行诊断").text_sm().font_semibold();
                            diag_row(
                                ui,
                                "核心领域库",
                                format_args!(
                                    "{} v{}",
                                    fovea_core::CORE_NAME,
                                    fovea_core::CORE_VERSION
                                ),
                            );
                            diag_row(
                                ui,
                                "本地存储",
                                format_args!(
                                    "SQLite {} · Schema v{}",
                                    self.journal_mode, self.counts.schema_version
                                ),
                            );
                            diag_row(ui, "渲染架构", "CPUI 0.1.3 · 纯 CPU 软渲染");
                        });
                });
            });
        });
    }
}

fn diag_row(ui: &mut Ui<'_>, label: &str, value: impl std::fmt::Display) {
    ui.row()
        .w_fill()
        .gap(8)
        .justify_between()
        .items_center()
        .children(|ui| {
            ui.text(label).text_sm().muted();
            ui.text(value).text_sm().mono().truncate();
        });
}

fn compute_sidebar_max_width(window_w: f32) -> f32 {
    (window_w - DIVIDER_WIDTH - (STAGE_MIN_WIDTH + DIVIDER_WIDTH + INSPECTOR_MIN_WIDTH))
        .clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH)
}

fn compute_stage_max_width(available_width: f32) -> f32 {
    (available_width - DIVIDER_WIDTH - INSPECTOR_MIN_WIDTH).max(STAGE_MIN_WIDTH)
}

fn compute_inspector_max_width(available_width: f32) -> f32 {
    (available_width - DIVIDER_WIDTH - STAGE_MIN_WIDTH).max(INSPECTOR_MIN_WIDTH)
}

fn compute_stage_width(available_width: f32, inspector_width: f32) -> f32 {
    let max_stage = compute_stage_max_width(available_width);
    let desired = available_width - DIVIDER_WIDTH - inspector_width;
    desired.clamp(STAGE_MIN_WIDTH, max_stage)
}

impl App for FoveaApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        let view_switched = self.handle_commands(ui);

        let (window_w, _) = ui.window_size();
        let sidebar_max = compute_sidebar_max_width(window_w);

        // `Ui::resizable` ties the `&mut sidebar_width` borrow to the returned `ResizableSecond`,
        // so read the second pane's exact laid-out width via `ui.available_width()` inside
        // `.second(...)`. CPUI triggers an automatic same-frame relayout whenever that width
        // changes during a drag or resize, avoiding stale single-pass width calculations.
        let mut sidebar_width = self.sidebar_width;
        ui.resizable(&mut sidebar_width)
            .min(SIDEBAR_MIN_WIDTH)
            .max(sidebar_max)
            .first(|ui| self.render_sidebar(ui, view_switched))
            .second(|ui| {
                let rest_width = ui.available_width();
                self.render_stage_and_inspector(ui, rest_width);
            });
        self.sidebar_width = sidebar_width;
    }
}

#[cfg(test)]
mod tests {
    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{Context, Key, Locale, Offscreen, Shortcut, Theme};
    use fovea_core::{SCHEMA_VERSION, Storage};
    use uuid::Uuid;

    use super::{
        DIVIDER_WIDTH, FoveaApp, INSPECTOR_DEFAULT_WIDTH, INSPECTOR_MIN_WIDTH, SIDEBAR_MAX_WIDTH,
        SIDEBAR_MIN_WIDTH, STAGE_MIN_WIDTH, compute_inspector_max_width, compute_sidebar_max_width,
        compute_stage_max_width, compute_stage_width,
    };
    use crate::views::{BuiltInView, default_keymap};

    fn headless_context(theme: Theme) -> Context {
        let mut ctx = Context::new(theme);
        ctx.set_locale(Locale::zh_cn());
        ctx.set_keymap(default_keymap());
        ctx
    }

    fn splitter_bounds(ctx: &Context) -> Vec<AccessRect> {
        let tree = ctx.accessibility();
        let mut bounds: Vec<AccessRect> = tree
            .nodes
            .iter()
            .filter(|(_, node)| node.role() == Role::Splitter)
            .filter_map(|(_, node)| node.bounds())
            .collect();
        bounds.sort_by(|a, b| a.x0.total_cmp(&b.x0));
        bounds
    }

    #[test]
    fn offscreen_first_frame_renders_three_pane_shell_in_light_and_dark_themes() {
        let storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");

        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());

        let first = ctx.frame(&mut target, &mut app);
        assert!(first.drawn, "first offscreen frame should draw");
        assert!(!first.quit, "first frame must not request quit");

        let snapshot = target.snapshot();
        assert_eq!((snapshot.width, snapshot.height), (1120, 740));
        assert_eq!(snapshot.pixels.len(), 1120 * 740);
        let first_pixel = snapshot.pixels[0];
        assert!(
            snapshot.pixels.iter().any(|&px| px != first_pixel),
            "rendered 3-pane frame should contain non-uniform painted pixels"
        );

        // Verify switching to dark theme also renders cleanly without panic.
        ctx.set_theme(Theme::dark());
        let dark_frame = ctx.frame(&mut target, &mut app);
        assert!(dark_frame.drawn, "dark theme frame should draw cleanly");
    }

    #[test]
    fn switching_views_and_refreshing_counts_syncs_with_in_memory_sqlite() {
        let storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        assert_eq!(app.active_view(), BuiltInView::Inbox);
        assert_eq!(app.counts().inbox_tasks, 0);
        assert_eq!(app.counts().active_projects, 0);
        assert_eq!(app.counts().active_tags, 0);
        assert_eq!(app.counts().flagged_tasks, 0);
        assert_eq!(app.counts().schema_version, SCHEMA_VERSION);

        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        ctx.frame(&mut target, &mut app);

        // Verify Mod+2 / Mod+3 / Mod+4 / Mod+1 shortcuts switch all 4 built-in views.
        for (digit, expected) in [
            ('2', BuiltInView::Projects),
            ('3', BuiltInView::Tags),
            ('4', BuiltInView::Flagged),
            ('1', BuiltInView::Inbox),
        ] {
            ctx.input.shortcuts.push(Shortcut::command(digit));
            let output = ctx.frame(&mut target, &mut app);
            assert!(output.drawn);
            assert_eq!(app.active_view(), expected);
        }

        // Insert live GTD records into in-memory SQLite (including inherited project flag
        // and a soft-deleted task that must be ignored).
        let now = "2026-12-03T08:00:00.000Z";
        let project_id = Uuid::new_v4().to_string();
        let inbox_task_id = Uuid::new_v4().to_string();
        let inherited_flag_task_id = Uuid::new_v4().to_string();
        let deleted_task_id = Uuid::new_v4().to_string();
        let tag_id = Uuid::new_v4().to_string();

        {
            let conn = app.storage_mut().connection_mut();
            conn.execute(
                "INSERT INTO projects (
                    id, title, sort_key, project_type, status, flagged, created_at, modified_at
                 ) VALUES (?1, ?2, ?3, 'parallel', 'active', 1, ?4, ?4)",
                rusqlite_params_4(&project_id, "CPUI 迁移", "a0", now),
            )
            .expect("insert active flagged project");

            conn.execute(
                "INSERT INTO tasks (
                    id, title, project_id, order_mode, sort_key, flagged, created_at, modified_at
                 ) VALUES (?1, ?2, NULL, 'parallel', 'a0', 0, ?3, ?3)",
                rusqlite_params_3(&inbox_task_id, "整理收件箱", now),
            )
            .expect("insert active inbox task");

            conn.execute(
                "INSERT INTO tasks (
                    id, title, project_id, order_mode, sort_key, flagged, created_at, modified_at
                 ) VALUES (?1, ?2, ?3, 'parallel', 'a1', 0, ?4, ?4)",
                rusqlite_params_4(&inherited_flag_task_id, "验证三栏布局", &project_id, now),
            )
            .expect("insert project task inheriting flag");

            conn.execute(
                "INSERT INTO tasks (
                    id, title, project_id, order_mode, sort_key, flagged, created_at, modified_at, deleted_at
                 ) VALUES (?1, ?2, NULL, 'parallel', 'a2', 1, ?3, ?3, ?3)",
                rusqlite_params_3(&deleted_task_id, "已删除任务", now),
            )
            .expect("insert soft-deleted task");

            conn.execute(
                "INSERT INTO tags (
                    id, title, sort_key, status, created_at, modified_at
                 ) VALUES (?1, ?2, 'a0', 'active', ?3, ?3)",
                rusqlite_params_3(&tag_id, "电脑前", now),
            )
            .expect("insert active tag");
        }

        // Trigger manual refresh via F5 shortcut through CPUI's keymap pipeline.
        ctx.input.shortcuts.push(Shortcut::new(Key::F5));
        let refreshed = ctx.frame(&mut target, &mut app);
        assert!(refreshed.drawn);

        assert_eq!(app.counts().inbox_tasks, 1);
        assert_eq!(app.counts().active_projects, 1);
        assert_eq!(app.counts().active_tags, 1);
        assert_eq!(app.counts().flagged_tasks, 1);
        assert_eq!(app.counts().schema_version, SCHEMA_VERSION);
    }

    #[test]
    fn quick_capture_draft_supports_chinese_text_and_submission_notice() {
        let storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        app.quick_capture_draft = "准备周会大纲与版本规划".to_string();

        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        let before = ctx.frame(&mut target, &mut app);
        assert!(before.drawn);
        assert_eq!(app.quick_capture_draft(), "准备周会大纲与版本规划");

        app.handle_quick_capture_submit();
        assert!(app.quick_capture_draft().is_empty());
        assert!(
            app.quick_capture_notice
                .as_deref()
                .is_some_and(|msg| msg.contains("准备周会大纲与版本规划"))
        );

        let after = ctx.frame(&mut target, &mut app);
        assert!(after.drawn);
    }

    #[test]
    fn focused_quick_capture_input_absorbs_digit_and_submits_on_enter() {
        let storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");

        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Inbox);

        let tree = ctx.accessibility();
        let input_bounds = tree
            .nodes
            .iter()
            .find(|(_, node)| {
                node.role() == Role::TextInput && node.label() == Some("快速收集任务标题")
            })
            .and_then(|(_, node)| node.bounds())
            .expect("quick-capture TextInput should exist in accessibility tree");
        let center = (
            ((input_bounds.x0 + input_bounds.x1) / 2.0) as f32,
            ((input_bounds.y0 + input_bounds.y1) / 2.0) as f32,
        );

        // Click the quick-capture TextInput to focus it via real pointer events.
        ctx.input.pointer = Some(center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        let press_frame = ctx.frame(&mut target, &mut app);
        assert!(press_frame.drawn);
        assert!(
            press_frame.ime,
            "clicking quick-capture TextInput should focus it and enable IME"
        );

        ctx.input.released = true;
        ctx.input.down = false;
        let release_frame = ctx.frame(&mut target, &mut app);
        assert!(release_frame.drawn);
        assert!(release_frame.ime);

        // Typing '2' while focused must enter the input buffer without switching sidebar views.
        ctx.input.shortcuts.push(Shortcut::new('2'));
        ctx.input.text.push('2');
        let digit_frame = ctx.frame(&mut target, &mut app);
        assert!(digit_frame.drawn);
        assert_eq!(
            app.active_view(),
            BuiltInView::Inbox,
            "typing '2' in focused quick-capture input must not switch sidebar view"
        );
        assert_eq!(app.quick_capture_draft(), "2");

        // Append Chinese text to verify mixed text entry while focused.
        ctx.input.text.push_str(" 号收件箱待办");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.quick_capture_draft(), "2 号收件箱待办");
        assert_eq!(app.active_view(), BuiltInView::Inbox);

        // Pressing Enter submits the quick-capture draft through CPUI's TextInput pipeline.
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        let submit_frame = ctx.frame(&mut target, &mut app);
        assert!(submit_frame.drawn);
        assert!(
            app.quick_capture_draft().is_empty(),
            "Enter should trigger quick-capture submit and clear the draft"
        );
        assert!(
            app.quick_capture_notice
                .as_deref()
                .is_some_and(|msg| msg.contains("2 号收件箱待办")),
            "submit notice should echo submitted draft, got: {:?}",
            app.quick_capture_notice
        );
        assert_eq!(app.active_view(), BuiltInView::Inbox);
    }

    #[test]
    fn offscreen_extreme_window_sizes_render_cleanly_and_bound_widescreen_inspector() {
        let storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        let mut ctx = headless_context(Theme::light());

        // 1. Minimum desktop window (840x560), even when sidebar previously stretched to max width.
        app.sidebar_width = SIDEBAR_MAX_WIDTH;
        let mut min_target =
            Offscreen::new(840.0, 560.0, 1.0).expect("840x560 offscreen should initialize");
        let min_frame = ctx.frame(&mut min_target, &mut app);
        assert!(min_frame.drawn && !min_frame.quit);
        let min_splitters = splitter_bounds(&ctx);
        assert_eq!(min_splitters.len(), 2, "expected outer and inner splitters");
        let (min_outer, min_inner) = (min_splitters[0], min_splitters[1]);
        assert!(
            min_outer.x0 <= 310.5,
            "at 840px width sidebar must clamp to <=310px, got x0={}",
            min_outer.x0
        );
        let min_inspector_w = (840.0 - min_inner.x1) as f32;
        assert!(
            min_inspector_w >= INSPECTOR_MIN_WIDTH - 0.5,
            "at 840px width inspector must preserve minimum width >= {INSPECTOR_MIN_WIDTH}, got {min_inspector_w}"
        );
        let min_tree = ctx.accessibility();
        for footer_text in ["快捷键", "当前视图：收件箱"] {
            let footer_bounds = min_tree
                .nodes
                .iter()
                .find(|(_, node)| {
                    node.label() == Some(footer_text) || node.value() == Some(footer_text)
                })
                .and_then(|(_, node)| node.bounds())
                .unwrap_or_else(|| panic!("footer text '{footer_text}' should be present"));
            assert!(
                footer_bounds.x1 <= min_inner.x0 + 0.5,
                "footer text '{footer_text}' should wrap without clipping past stage right edge {} (got x1={})",
                min_inner.x0,
                footer_bounds.x1
            );
        }

        // 2. Ultra-small defensive window (320x240) must render cleanly without panicking.
        let mut tiny_target =
            Offscreen::new(320.0, 240.0, 1.0).expect("320x240 offscreen should initialize");
        let tiny_frame = ctx.frame(&mut tiny_target, &mut app);
        assert!(tiny_frame.drawn && !tiny_frame.quit);

        // 3. 2K widescreen (2560x1440): excess width belongs to stage, inspector stays <= max width.
        app.sidebar_width = super::SIDEBAR_DEFAULT_WIDTH;
        let mut wide_target =
            Offscreen::new(2560.0, 1440.0, 1.0).expect("2560x1440 offscreen should initialize");
        let wide_frame = ctx.frame(&mut wide_target, &mut app);
        assert!(wide_frame.drawn && !wide_frame.quit);

        let wide_splitters = splitter_bounds(&ctx);
        assert_eq!(
            wide_splitters.len(),
            2,
            "expected outer and inner splitters"
        );
        let (wide_outer, wide_inner) = (wide_splitters[0], wide_splitters[1]);
        let rendered_stage_w = (wide_inner.x0 - wide_outer.x1) as f32;
        let rendered_inspector_w = (2560.0 - wide_inner.x1) as f32;

        assert!(
            rendered_stage_w > 1800.0,
            "2K widescreen should allocate excess width to central stage (>1800px), got {rendered_stage_w}"
        );
        assert!(
            (rendered_inspector_w - INSPECTOR_DEFAULT_WIDTH).abs() <= 1.0,
            "2K widescreen default inspector width should remain compact at {INSPECTOR_DEFAULT_WIDTH}, got {rendered_inspector_w}"
        );
        assert!(
            (app.inspector_width - INSPECTOR_DEFAULT_WIDTH).abs() <= 0.5,
            "stored inspector_width should stay at default {INSPECTOR_DEFAULT_WIDTH}, got {}",
            app.inspector_width
        );

        // Verify dragging the outer splitter updates stage width in the same frame without
        // drifting the inspector width by a stale single-pass offset.
        let outer_center = (
            ((wide_outer.x0 + wide_outer.x1) / 2.0) as f32,
            ((wide_outer.y0 + wide_outer.y1) / 2.0) as f32,
        );
        ctx.input.pointer = Some(outer_center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut wide_target, &mut app).drawn);

        ctx.input.pointer = Some((outer_center.0 + 48.0, outer_center.1));
        ctx.input.down = true;
        assert!(ctx.frame(&mut wide_target, &mut app).drawn);
        let dragged_splitters = splitter_bounds(&ctx);
        let dragged_inspector_w = (2560.0 - dragged_splitters[1].x1) as f32;
        assert!(
            (dragged_inspector_w - INSPECTOR_DEFAULT_WIDTH).abs() <= 1.0,
            "dragging outer splitter should keep inspector width steady in the same frame, got {dragged_inspector_w}"
        );

        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut wide_target, &mut app).drawn);

        // Verify dragging the inner splitter right on 2K widescreen smoothly narrows inspector.
        let wide_inner = splitter_bounds(&ctx)[1];
        let handle_center = (
            ((wide_inner.x0 + wide_inner.x1) / 2.0) as f32,
            ((wide_inner.y0 + wide_inner.y1) / 2.0) as f32,
        );
        ctx.input.pointer = Some(handle_center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut wide_target, &mut app).drawn);

        ctx.input.pointer = Some((handle_center.0 + 40.0, handle_center.1));
        ctx.input.down = true;
        assert!(ctx.frame(&mut wide_target, &mut app).drawn);

        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut wide_target, &mut app).drawn);

        assert!(
            app.inspector_width < INSPECTOR_DEFAULT_WIDTH
                && app.inspector_width >= INSPECTOR_MIN_WIDTH,
            "dragging inner splitter right on 2K screen should shrink inspector toward min, got {}",
            app.inspector_width
        );
    }

    #[test]
    fn offscreen_widescreen_left_drag_inner_splitter_does_not_jump_on_release() {
        let storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        let mut ctx = headless_context(Theme::light());
        let mut target =
            Offscreen::new(2560.0, 1440.0, 1.0).expect("2560x1440 offscreen should initialize");

        assert!(ctx.frame(&mut target, &mut app).drawn);
        let initial_splitters = splitter_bounds(&ctx);
        assert_eq!(initial_splitters.len(), 2);
        let initial_inner = initial_splitters[1];
        let grab_point = (
            ((initial_inner.x0 + initial_inner.x1) / 2.0) as f32,
            ((initial_inner.y0 + initial_inner.y1) / 2.0) as f32,
        );

        // Press and drag inner splitter 900px to the left on 2560x1440.
        ctx.input.pointer = Some(grab_point);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let dragged_target_x = grab_point.0 - 900.0;
        ctx.input.pointer = Some((dragged_target_x, grab_point.1));
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let held_splitters = splitter_bounds(&ctx);
        let held_inner = held_splitters[1];
        let held_stage_w = (held_inner.x0 - held_splitters[0].x1) as f32;
        let held_inspector_w = (2560.0 - held_inner.x1) as f32;
        assert!(
            held_stage_w >= STAGE_MIN_WIDTH - 0.5,
            "stage must respect minimum width during left drag, got {held_stage_w}"
        );
        assert!(
            held_inspector_w > INSPECTOR_DEFAULT_WIDTH + 850.0,
            "dragging left 900px should widen inspector smoothly, got {held_inspector_w}"
        );

        // Release mouse button without moving pointer: splitter must have zero snap-back jump.
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let released_inner = splitter_bounds(&ctx)[1];
        assert!(
            (released_inner.x0 - held_inner.x0).abs() <= 0.5,
            "inner splitter jumped on release: held x0={}, released x0={}",
            held_inner.x0,
            released_inner.x0
        );

        // Render another idle frame after release to ensure layout stays completely steady.
        let _ = ctx.frame(&mut target, &mut app);
        let settled_inner = splitter_bounds(&ctx)[1];
        assert!(
            (settled_inner.x0 - held_inner.x0).abs() <= 0.5,
            "inner splitter drifted on post-release frame: held x0={}, settled x0={}",
            held_inner.x0,
            settled_inner.x0
        );

        // Also drag far past the left limit (e.g. -2000px) and confirm stage clamps cleanly
        // at STAGE_MIN_WIDTH with zero jump on release.
        let grab2 = (
            ((settled_inner.x0 + settled_inner.x1) / 2.0) as f32,
            ((settled_inner.y0 + settled_inner.y1) / 2.0) as f32,
        );
        ctx.input.pointer = Some(grab2);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut app).drawn);

        ctx.input.pointer = Some((grab2.0 - 2000.0, grab2.1));
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let clamped_held = splitter_bounds(&ctx);
        let clamped_stage_w = (clamped_held[1].x0 - clamped_held[0].x1) as f32;
        assert!(
            (clamped_stage_w - STAGE_MIN_WIDTH).abs() <= 1.0,
            "extreme left drag should clamp stage at STAGE_MIN_WIDTH={STAGE_MIN_WIDTH}, got {clamped_stage_w}"
        );

        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let clamped_released = splitter_bounds(&ctx)[1];
        assert!(
            (clamped_released.x0 - clamped_held[1].x0).abs() <= 0.5,
            "clamped left drag jumped on release: held x0={}, released x0={}",
            clamped_held[1].x0,
            clamped_released.x0
        );
    }

    #[test]
    fn offscreen_min_window_long_capture_notice_scrolls_vertically_without_clipping_footer() {
        let storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        let mut ctx = headless_context(Theme::light());

        // Stretch sidebar to maximum so stage sits at its narrowest 260px width inside 840x560,
        // then submit a long Chinese capture draft that creates a tall multi-line notice alert.
        app.sidebar_width = SIDEBAR_MAX_WIDTH;
        app.quick_capture_draft = "规划第三季度纯原生桌面版核心功能迭代、SQLite WAL 在线备份演练、无障碍快捷键核对、多分辨率三栏布局回归测试以及离线导入导出一致性校验清单".repeat(3);
        app.handle_quick_capture_submit();

        let mut target =
            Offscreen::new(840.0, 560.0, 1.0).expect("840x560 offscreen should initialize");
        let first = ctx.frame(&mut target, &mut app);
        assert!(first.drawn && !first.quit);

        let splitters = splitter_bounds(&ctx);
        assert_eq!(splitters.len(), 2);
        let (outer, inner) = (splitters[0], splitters[1]);
        let tree = ctx.accessibility();

        // Footer must remain fully inside the 840x560 window bounds (never pushed off bottom).
        let footer_label = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("快捷键") || node.value() == Some("快捷键"))
            .and_then(|(_, node)| node.bounds())
            .expect("footer shortcut hint should be present");
        let footer_view = tree
            .nodes
            .iter()
            .find(|(_, node)| {
                node.label() == Some("当前视图：收件箱") || node.value() == Some("当前视图：收件箱")
            })
            .and_then(|(_, node)| node.bounds())
            .expect("footer current view indicator should be present");
        assert!(
            footer_label.y1 <= 560.0 + 0.5 && footer_view.y1 <= 560.0 + 0.5,
            "footer must stay visible inside 560px height, got label y1={}, view y1={}",
            footer_label.y1,
            footer_view.y1
        );
        assert!(
            footer_label.x1 <= inner.x0 + 0.5 && footer_view.x1 <= inner.x0 + 0.5,
            "footer must stay within stage right edge {}",
            inner.x0
        );

        let sync_btn_before = tree
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Button && node.label() == Some("同步工作区数据"))
            .and_then(|(_, node)| node.bounds())
            .expect("stage empty-state refresh button should exist in accessibility tree");
        assert!(
            sync_btn_before.y1 > footer_label.y0,
            "precondition: long notice on 840x560 should push empty-state button past scroll fold (btn y1={}, footer y0={})",
            sync_btn_before.y1,
            footer_label.y0
        );

        // Scroll downward inside the central stage scroll container.
        let stage_mid = (
            ((outer.x1 + inner.x0) / 2.0) as f32,
            ((footer_label.y0 / 2.0) as f32).max(160.0),
        );
        ctx.input.pointer = Some(stage_mid);
        ctx.input.scroll = 480.0;
        let scrolled = ctx.frame(&mut target, &mut app);
        assert!(scrolled.drawn);

        let scrolled_tree = ctx.accessibility();
        let sync_btn_after = scrolled_tree
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Button && node.label() == Some("同步工作区数据"))
            .and_then(|(_, node)| node.bounds())
            .expect("stage empty-state refresh button should exist after scrolling");
        assert!(
            sync_btn_after.y0 < sync_btn_before.y0 - 20.0,
            "vertical scroll should move stage content upward: before y0={}, after y0={}",
            sync_btn_before.y0,
            sync_btn_after.y0
        );
        assert!(
            sync_btn_after.y1 <= footer_label.y0 + 0.5,
            "scrolled button should be revealed above the footer: btn y1={}, footer y0={}",
            sync_btn_after.y1,
            footer_label.y0
        );
    }

    #[test]
    fn offscreen_shortcuts_and_focused_sidebar_arrows_navigate_without_breaking_text_input() {
        let storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");

        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Inbox);

        // 1. Removed printable Alt+1..4 aliases must NOT trigger view switching.
        for digit in ['2', '3', '4', '1'] {
            ctx.input.shortcuts.push(Shortcut::new(digit).alt());
            let _ = ctx.frame(&mut target, &mut app);
            assert_eq!(
                app.active_view(),
                BuiltInView::Inbox,
                "Alt+{digit} must no longer trigger view switching"
            );
        }

        // 2. Alt+Down / Alt+Up cycle views with wrap-around.
        ctx.input.shortcuts.push(Shortcut::new(Key::Down).alt());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Projects);

        ctx.input.shortcuts.push(Shortcut::new(Key::Up).alt());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Inbox);

        ctx.input.shortcuts.push(Shortcut::new(Key::Up).alt());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Flagged);

        // 3. Removed Alt+R must NOT refresh, while standard Mod+R refreshes workspace counts.
        let now = "2026-12-03T11:00:00.000Z";
        app.storage_mut()
            .connection_mut()
            .execute(
                "INSERT INTO tasks (
                    id, title, project_id, order_mode, sort_key, flagged, created_at, modified_at
                 ) VALUES (?1, ?2, NULL, 'parallel', 'a0', 0, ?3, ?3)",
                [
                    Uuid::new_v4().to_string().as_str(),
                    "Mod+R 刷新测试任务",
                    now,
                ],
            )
            .expect("insert inbox task for refresh shortcut test");
        ctx.input.shortcuts.push(Shortcut::new('r').alt());
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.counts().inbox_tasks,
            0,
            "removed Alt+R shortcut must not trigger workspace refresh"
        );

        ctx.input.shortcuts.push(Shortcut::command('r'));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.counts().inbox_tasks, 1);

        // 4. Focusing a sidebar item enables Up/Down/Home/End navigation across views.
        let inbox_bounds = ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Link && node.label() == Some("收件箱"))
            .and_then(|(_, node)| node.bounds())
            .expect("Inbox sidebar item should exist in accessibility tree");
        let inbox_center = (
            ((inbox_bounds.x0 + inbox_bounds.x1) / 2.0) as f32,
            ((inbox_bounds.y0 + inbox_bounds.y1) / 2.0) as f32,
        );
        ctx.input.pointer = Some(inbox_center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Inbox);

        ctx.input.push_key(Key::Down);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Projects);

        ctx.input.push_key(Key::End);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Flagged);

        ctx.input.push_key(Key::Home);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Inbox);

        ctx.input.push_key(Key::Up);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Flagged);

        // Simulating a real winit Alt+Down press (which pushes both Shortcut(Alt+Down) and Key::Down)
        // while a sidebar item is focused must step exactly once (Flagged -> Inbox, no double-step).
        ctx.input.shortcuts.push(Shortcut::new(Key::Down).alt());
        ctx.input.push_key(Key::Down);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Inbox);

        // 5. Focusing quick-capture TextInput keeps Up/Down/Home/End and Alt+Up/Alt+Down
        //    from hijacking view selection or disturbing text entry.
        let input_bounds = ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, node)| {
                node.role() == Role::TextInput && node.label() == Some("快速收集任务标题")
            })
            .and_then(|(_, node)| node.bounds())
            .expect("quick-capture TextInput should exist in accessibility tree");
        let input_center = (
            ((input_bounds.x0 + input_bounds.x1) / 2.0) as f32,
            ((input_bounds.y0 + input_bounds.y1) / 2.0) as f32,
        );
        ctx.input.pointer = Some(input_center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.released = true;
        ctx.input.down = false;
        let focused_input = ctx.frame(&mut target, &mut app);
        assert!(focused_input.ime);

        ctx.input.text.push_str("输入测试");
        ctx.input.push_key(Key::Home);
        ctx.input.push_key(Key::End);
        ctx.input.push_key(Key::Down);
        ctx.input.push_key(Key::Up);
        ctx.input.shortcuts.push(Shortcut::new(Key::Down).alt());
        ctx.input.shortcuts.push(Shortcut::new(Key::Up).alt());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.active_view(),
            BuiltInView::Inbox,
            "arrow keys and Alt+Up/Down while TextInput is focused must not switch sidebar view"
        );
        assert_eq!(app.quick_capture_draft(), "输入测试");
    }

    #[test]
    fn focused_quick_capture_input_blocks_alt_char_actions_and_keeps_shortcuts_clean() {
        let storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");

        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Inbox);

        // Focus quick-capture TextInput via real pointer click.
        let input_bounds = ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, node)| {
                node.role() == Role::TextInput && node.label() == Some("快速收集任务标题")
            })
            .and_then(|(_, node)| node.bounds())
            .expect("quick-capture TextInput should exist in accessibility tree");
        let input_center = (
            ((input_bounds.x0 + input_bounds.x1) / 2.0) as f32,
            ((input_bounds.y0 + input_bounds.y1) / 2.0) as f32,
        );
        ctx.input.pointer = Some(input_center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).ime);

        // Insert a pending DB row so we can distinguish whether Refresh fired.
        app.storage_mut()
            .connection_mut()
            .execute(
                "INSERT INTO tasks (
                    id, title, project_id, order_mode, sort_key, flagged, created_at, modified_at
                 ) VALUES (?1, ?2, NULL, 'parallel', 'a0', 0, ?3, ?3)",
                [
                    Uuid::new_v4().to_string().as_str(),
                    "快捷键防泄漏任务",
                    "2026-12-03T12:30:00.000Z",
                ],
            )
            .expect("insert inbox task");

        // 1. Simulate Windows winit delivering both `Alt+2` / `Alt+R` shortcuts and same-frame
        //    printable text while TextInput is focused: neither view switching nor refresh may
        //    fire, because Alt+<char> aliases have been removed.
        ctx.input.text.push_str("草稿");
        assert!(ctx.frame(&mut target, &mut app).drawn);

        ctx.input.shortcuts.push(Shortcut::new('2').alt());
        ctx.input.text.push('2');
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Inbox);
        assert_eq!(app.quick_capture_draft(), "草稿2");

        ctx.input.shortcuts.push(Shortcut::new('r').alt());
        ctx.input.text.push('r');
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Inbox);
        assert_eq!(app.counts().inbox_tasks, 0);
        assert_eq!(app.quick_capture_draft(), "草稿2r");

        // 2. Standard desktop shortcuts (`Mod+1..4`, `F5`, `Mod+R`) emit no printable text in
        //    CPUI/winit and switch views / refresh counts cleanly without mutating the draft.
        app.quick_capture_draft = "无泄漏草稿".to_string();
        for (digit, expected) in [
            ('2', BuiltInView::Projects),
            ('3', BuiltInView::Tags),
            ('4', BuiltInView::Flagged),
            ('1', BuiltInView::Inbox),
        ] {
            ctx.input.shortcuts.push(Shortcut::command(digit));
            assert!(ctx.frame(&mut target, &mut app).drawn);
            assert_eq!(app.active_view(), expected);
            assert_eq!(
                app.quick_capture_draft(),
                "无泄漏草稿",
                "Mod+{digit} must switch views without leaking characters into TextInput"
            );
        }

        ctx.input.shortcuts.push(Shortcut::command('r'));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.counts().inbox_tasks, 1);
        assert_eq!(app.quick_capture_draft(), "无泄漏草稿");

        ctx.input.shortcuts.push(Shortcut::new(Key::F5));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.counts().inbox_tasks, 1);
        assert_eq!(app.quick_capture_draft(), "无泄漏草稿");
    }

    #[test]
    fn three_pane_layout_math_handles_minimum_tiny_and_4k_windows() {
        assert_eq!(compute_sidebar_max_width(840.0), 310.0);
        assert_eq!(compute_sidebar_max_width(320.0), SIDEBAR_MIN_WIDTH);
        assert_eq!(compute_sidebar_max_width(2560.0), SIDEBAR_MAX_WIDTH);

        let avail_4k = 3840.0 - super::SIDEBAR_DEFAULT_WIDTH - DIVIDER_WIDTH;
        let max_stage_4k = compute_stage_max_width(avail_4k);
        assert_eq!(max_stage_4k, avail_4k - DIVIDER_WIDTH - INSPECTOR_MIN_WIDTH);
        let max_inspector_4k = compute_inspector_max_width(avail_4k);
        assert_eq!(max_inspector_4k, avail_4k - DIVIDER_WIDTH - STAGE_MIN_WIDTH);
        let stage_4k = compute_stage_width(avail_4k, INSPECTOR_DEFAULT_WIDTH);
        let inspector_4k = avail_4k - DIVIDER_WIDTH - stage_4k;
        assert!((inspector_4k - INSPECTOR_DEFAULT_WIDTH).abs() < 0.01);
        assert!(stage_4k > STAGE_MIN_WIDTH);
    }

    fn rusqlite_params_3<'a>(a: &'a str, b: &'a str, c: &'a str) -> [&'a str; 3] {
        [a, b, c]
    }

    fn rusqlite_params_4<'a>(a: &'a str, b: &'a str, c: &'a str, d: &'a str) -> [&'a str; 4] {
        [a, b, c, d]
    }
}
