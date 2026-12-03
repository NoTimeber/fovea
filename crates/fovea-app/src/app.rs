//! CPUI immediate-mode application state and 3-pane Simplified Chinese desktop shell.

use std::path::Path;

use cpui::{App, IconName, Style, Ui};
use fovea_core::{CoreResult, Storage, WorkspaceCounts};

use crate::error::AppResult;
use crate::views::{AppCommand, BuiltInView};

/// Logical pixel width of CPUI's resizable divider handle (`HANDLE` in `cpui::ui::resizable`).
const DIVIDER_WIDTH: f32 = 5.0;

const SIDEBAR_DEFAULT_WIDTH: f32 = 236.0;
const SIDEBAR_MIN_WIDTH: f32 = 190.0;
const SIDEBAR_MAX_WIDTH: f32 = 320.0;

const STAGE_MIN_WIDTH: f32 = 260.0;
const STAGE_MAX_WIDTH: f32 = 1600.0;

const INSPECTOR_DEFAULT_WIDTH: f32 = 320.0;
const INSPECTOR_MIN_WIDTH: f32 = 260.0;
const INSPECTOR_MAX_WIDTH: f32 = 460.0;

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
    pub fn open(path: impl AsRef<Path>) -> AppResult<Self> {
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

    fn handle_commands(&mut self, ui: &Ui<'_>) {
        if ui.action(AppCommand::ViewInbox) {
            self.active_view = BuiltInView::Inbox;
        } else if ui.action(AppCommand::ViewProjects) {
            self.active_view = BuiltInView::Projects;
        } else if ui.action(AppCommand::ViewTags) {
            self.active_view = BuiltInView::Tags;
        } else if ui.action(AppCommand::ViewFlagged) {
            self.active_view = BuiltInView::Flagged;
        }

        if ui.action(AppCommand::Refresh) {
            let _ = self.refresh();
        }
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

    fn render_sidebar(&mut self, ui: &mut Ui<'_>) {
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
                for &view in BuiltInView::all() {
                    let shortcut = ui.key_for(view.command());
                    let count = view.count(&self.counts);
                    ui.sidebar_item(&mut self.active_view, view, view.label())
                        .icon(view.icon())
                        .badge(count)
                        .when_some(shortcut, |item, key| {
                            item.tooltip(format_args!("{} ({key})", view.label()))
                        });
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
        let initial_stage_width = compute_stage_width(available_width, self.inspector_width);
        let mut stage_width = initial_stage_width;
        ui.resizable(&mut stage_width)
            .min(STAGE_MIN_WIDTH)
            .max(STAGE_MAX_WIDTH)
            .first(|ui| self.render_stage(ui))
            .second(|ui| self.render_inspector(ui));

        if (stage_width - initial_stage_width).abs() > 0.5 && available_width > 0.0 {
            self.inspector_width = (available_width - DIVIDER_WIDTH - stage_width)
                .clamp(INSPECTOR_MIN_WIDTH, INSPECTOR_MAX_WIDTH);
        }
    }

    fn render_stage(&mut self, ui: &mut Ui<'_>) {
        let t = ui.theme();
        let view = self.active_view;
        let active_count = view.count(&self.counts);

        ui.column().fill().bg(t.background).children(|ui| {
            // Stage header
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

            // Footer keyboard hint bar
            ui.separator();
            ui.row()
                .w_fill()
                .px(24)
                .py(8)
                .gap(12)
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
                    ui.spacer();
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

fn compute_stage_width(available_width: f32, inspector_width: f32) -> f32 {
    let max_stage = (available_width - DIVIDER_WIDTH - INSPECTOR_MIN_WIDTH).max(STAGE_MIN_WIDTH);
    let desired = available_width - DIVIDER_WIDTH - inspector_width;
    desired.clamp(STAGE_MIN_WIDTH, max_stage)
}

impl App for FoveaApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        self.handle_commands(ui);

        let (window_w, _) = ui.window_size();
        let rest_width = (window_w - self.sidebar_width - DIVIDER_WIDTH).max(0.0);

        let mut sidebar_width = self.sidebar_width;
        ui.resizable(&mut sidebar_width)
            .min(SIDEBAR_MIN_WIDTH)
            .max(SIDEBAR_MAX_WIDTH)
            .first(|ui| self.render_sidebar(ui))
            .second(|ui| self.render_stage_and_inspector(ui, rest_width));
        self.sidebar_width = sidebar_width;
    }
}

#[cfg(test)]
mod tests {
    use cpui::{Context, Key, Locale, Offscreen, Shortcut, Theme};
    use fovea_core::{SCHEMA_VERSION, Storage};
    use uuid::Uuid;

    use super::FoveaApp;
    use crate::views::{BuiltInView, default_keymap};

    fn headless_context(theme: Theme) -> Context {
        let mut ctx = Context::new(theme);
        ctx.set_locale(Locale::zh_cn());
        ctx.set_keymap(default_keymap());
        ctx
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

    fn rusqlite_params_3<'a>(a: &'a str, b: &'a str, c: &'a str) -> [&'a str; 3] {
        [a, b, c]
    }

    fn rusqlite_params_4<'a>(a: &'a str, b: &'a str, c: &'a str, d: &'a str) -> [&'a str; 4] {
        [a, b, c, d]
    }
}
