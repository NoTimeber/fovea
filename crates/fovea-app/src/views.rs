//! Built-in GTD navigation views (`F-50`) and desktop keyboard commands.

use cpui::{Color, IconName, Keymap};
use fovea_core::{TaskViewFilter, WorkspaceCounts};

use crate::theme::{
    COLOR_FLAGGED, COLOR_FORECAST, COLOR_INBOX, COLOR_PROJECTS, COLOR_REVIEW, COLOR_TAGS,
};

/// Built-in v0.2 navigation views specified by requirements `F-50`, `F-51`, and `F-52`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BuiltInView {
    /// Unassigned tasks (`project_id IS NULL`).
    #[default]
    Inbox,
    /// Active projects organized by folders.
    Projects,
    /// Cross-cutting context/person/energy tags.
    Tags,
    /// Chronological Forecast calendar timeline (`F-51`).
    Forecast,
    /// Directly flagged or project-inherited flagged tasks.
    Flagged,
    /// Periodic GTD project review workbench (`F-52`).
    Review,
}

impl BuiltInView {
    /// All built-in views in sidebar rail display order (matching the OmniFocus 4 reference).
    pub const ALL: [BuiltInView; 6] = [
        BuiltInView::Inbox,
        BuiltInView::Projects,
        BuiltInView::Tags,
        BuiltInView::Forecast,
        BuiltInView::Flagged,
        BuiltInView::Review,
    ];

    /// Returns all built-in views in display order.
    pub const fn all() -> &'static [BuiltInView] {
        &Self::ALL
    }

    /// Simplified Chinese navigation label matching the OmniFocus 4 reference layout.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Inbox => "收件箱",
            Self::Projects => "项目",
            Self::Tags => "标签",
            Self::Forecast => "预测",
            Self::Flagged => "已标注",
            Self::Review => "检查",
        }
    }

    /// Semantic accent color for the view icon, rail indicator, and stage heading.
    pub const fn accent_color(self, dark: bool) -> Color {
        if dark {
            match self {
                Self::Inbox => Color::hex(0x7C88E8),
                Self::Projects => Color::hex(0x53A8FF),
                Self::Tags => Color::hex(0xA47FFF),
                Self::Forecast => Color::hex(0xF97066),
                Self::Flagged => Color::hex(0xFB9E28),
                Self::Review => Color::hex(0x8098F9),
            }
        } else {
            match self {
                Self::Inbox => COLOR_INBOX,
                Self::Projects => COLOR_PROJECTS,
                Self::Tags => COLOR_TAGS,
                Self::Forecast => COLOR_FORECAST,
                Self::Flagged => COLOR_FLAGGED,
                Self::Review => COLOR_REVIEW,
            }
        }
    }

    /// Dynamic gray subtitle shown directly beneath the themed stage heading.
    pub fn count_subtitle(self, count: usize, include_closed: bool) -> String {
        self.count_subtitle_for_filter(count, TaskViewFilter::from_include_closed(include_closed))
    }

    /// Dynamic gray subtitle shown directly beneath the themed stage heading for a [`TaskViewFilter`].
    pub fn count_subtitle_for_filter(self, count: usize, filter: TaskViewFilter) -> String {
        let base = match self {
            Self::Inbox => format!("{count} 个收件箱项"),
            Self::Projects => format!("{count} 个项目"),
            Self::Tags => format!("{count} 个标签"),
            Self::Forecast => format!("{count} 个排期项"),
            Self::Flagged => format!("{count} 个已标注项"),
            Self::Review => format!("{count} 个待检查项目"),
        };
        match filter {
            TaskViewFilter::NextOnly => format!("{base} · 仅下一步"),
            TaskViewFilter::AvailableOnly => format!("{base} · 仅可执行"),
            TaskViewFilter::Remaining => base,
            TaskViewFilter::All => format!("{base} · 含已完成/已放弃"),
        }
    }

    /// Empty-state headline shown when no items are rendered yet.
    pub const fn empty_title(self) -> &'static str {
        match self {
            Self::Inbox => "收件箱已清空",
            Self::Projects => "暂无进行中的项目",
            Self::Tags => "暂无活跃标签",
            Self::Forecast => "近期暂无排期任务",
            Self::Flagged => "暂无已标注任务",
            Self::Review => "所有项目均已按期检查完毕 ☕",
        }
    }

    /// Empty-state guidance explaining what belongs in the current view.
    pub const fn empty_description(self) -> &'static str {
        match self {
            Self::Inbox => {
                "在上方快速收集栏输入标题并按回车，或点击顶部「新建动作」立即记录新事项。"
            }
            Self::Projects => {
                "项目按文件夹组织多步骤成果，项目截止日期与旗标会自动向下继承至子任务。"
            }
            Self::Tags => "标签用于按场景、人物或精力横向筛选任务，单个任务可关联多个标签。",
            Self::Forecast => {
                "为任务设置截止或推迟日期后，即可在此按逾期、今日与未来日程清晰统筹安排。"
            }
            Self::Flagged => "点击任意任务右侧的旗标按钮即可将其标为重点行动并汇总至此视图。",
            Self::Review => "定期回顾活跃与搁置项目，确保每个进行中的项目都有清晰的下一步行动。",
        }
    }

    /// Built-in CPUI stroke icon matching the view's semantics.
    pub const fn icon(self) -> IconName {
        match self {
            Self::Inbox => IconName::Inbox,
            Self::Projects => IconName::Folders,
            Self::Tags => IconName::Tag,
            Self::Forecast => IconName::Calendar,
            Self::Flagged => IconName::Flag,
            Self::Review => IconName::Coffee,
        }
    }

    /// Extracts the matching live counter from [`WorkspaceCounts`].
    pub const fn count(self, counts: &WorkspaceCounts) -> u64 {
        match self {
            Self::Inbox => counts.inbox_tasks,
            Self::Projects => counts.active_projects,
            Self::Tags => counts.active_tags,
            Self::Forecast => counts.forecast_due_tasks,
            Self::Flagged => counts.flagged_tasks,
            Self::Review => counts.due_review_projects,
        }
    }

    /// Zero-based position of this view in [`Self::ALL`].
    pub const fn index(self) -> usize {
        match self {
            Self::Inbox => 0,
            Self::Projects => 1,
            Self::Tags => 2,
            Self::Forecast => 3,
            Self::Flagged => 4,
            Self::Review => 5,
        }
    }

    /// Returns the previous built-in view in sidebar display order (wrapping around).
    pub const fn prev(self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }

    /// Returns the next built-in view in sidebar display order (wrapping around).
    pub const fn next(self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    /// Keyboard action bound to switching directly to this view.
    pub const fn command(self) -> AppCommand {
        match self {
            Self::Inbox => AppCommand::ViewInbox,
            Self::Projects => AppCommand::ViewProjects,
            Self::Tags => AppCommand::ViewTags,
            Self::Forecast => AppCommand::ViewForecast,
            Self::Flagged => AppCommand::ViewFlagged,
            Self::Review => AppCommand::ViewReview,
        }
    }
}

cpui::actions! {
    /// Top-level keyboard and toolbar commands for the Fovea desktop shell.
    pub enum AppCommand {
        /// Switch to the Inbox view (`Ctrl+1` / `⌘1`).
        ViewInbox = "view-inbox",
        /// Switch to the Projects view (`Ctrl+2` / `⌘2`).
        ViewProjects = "view-projects",
        /// Switch to the Tags view (`Ctrl+3` / `⌘3`).
        ViewTags = "view-tags",
        /// Switch to the Flagged view (`Ctrl+4` / `⌘4`).
        ViewFlagged = "view-flagged",
        /// Switch to the Forecast view (`Ctrl+5` / `⌘5`).
        ViewForecast = "view-forecast",
        /// Switch to the Review view (`Ctrl+6` / `⌘6`).
        ViewReview = "view-review",
        /// Switch to the previous built-in view (`Alt+Up`).
        PrevView = "prev-view",
        /// Switch to the next built-in view (`Alt+Down`).
        NextView = "next-view",
        /// Navigate backward in view history (`Alt+Left`).
        NavBack = "nav-back",
        /// Navigate forward in view history (`Alt+Right`).
        NavForward = "nav-forward",
        /// Create a new task in the current context (`Ctrl+N` / `⌘N`).
        NewTask = "new-task",
        /// Focus the quick-entry capture input (`Ctrl+Shift+N` / `⌘Shift+N`).
        FocusQuickEntry = "focus-quick-entry",
        /// Focus the top toolbar search input (`Ctrl+F` / `⌘F`).
        FocusSearch = "focus-search",
        /// Focus the top toolbar search input in global Everywhere scope (`Ctrl+Shift+F` / `⌘Shift+F`).
        FocusGlobalSearch = "focus-global-search",
        /// Toggle left narrow icon rail visibility (`Ctrl+B` / `⌘B`).
        ToggleSidebar = "toggle-sidebar",
        /// Toggle right inspector panel visibility (`Ctrl+I` / `⌘I`).
        ToggleInspector = "toggle-inspector",
        /// Toggle displaying completed/dropped tasks (`Ctrl+Shift+H` / `⌘Shift+H`).
        ToggleIncludeClosed = "toggle-include-closed",
        /// Move the currently selected task up among its siblings (`Ctrl+Shift+Up`).
        MoveTaskUp = "move-task-up",
        /// Move the currently selected task down among its siblings (`Ctrl+Shift+Down`).
        MoveTaskDown = "move-task-down",
        /// Indent the currently selected task beneath its preceding sibling (`Ctrl+]` / `⌘]`).
        IndentTask = "indent-task",
        /// Outdent (promote) the currently selected task one level up (`Ctrl+[` / `⌘[`).
        OutdentTask = "outdent-task",
        /// Re-query workspace counts and current view from SQLite (`F5` / `Ctrl+R` / `⌘R`).
        Refresh = "refresh",
    }
}

/// Builds Fovea's default cross-platform [`Keymap`].
///
/// Uses standard non-leaking desktop shortcuts: `mod-1`..`mod-6` (`Ctrl+1..6` on Windows/Linux,
/// `⌘1..6` on macOS) for direct built-in view switching, `mod-n` for new action, `mod-f` for
/// search, `mod-shift-f` for global search, `alt-up` / `alt-down` for cycling views, `alt-left` /
/// `alt-right` for navigation history, and `f5` / `mod-r` for manual workspace refresh with the
/// platform-idiomatic primary key listed first (`⌘R` on macOS, `F5` on Windows/Linux). Printable
/// `Alt+<char>` bindings (`alt-1`..`alt-6`, `alt-r`) are intentionally omitted because Windows
/// `winit` emits printable text in the same frame when a `TextInput` is focused.
pub fn default_keymap() -> Keymap {
    default_keymap_for(cfg!(target_os = "macos"))
}

fn default_keymap_for(is_macos: bool) -> Keymap {
    let keymap = Keymap::new()
        .bind("mod-1", AppCommand::ViewInbox)
        .bind("mod-2", AppCommand::ViewProjects)
        .bind("mod-3", AppCommand::ViewTags)
        .bind("mod-4", AppCommand::ViewFlagged)
        .bind("mod-5", AppCommand::ViewForecast)
        .bind("mod-6", AppCommand::ViewReview)
        .bind("alt-up", AppCommand::PrevView)
        .bind("alt-down", AppCommand::NextView)
        .bind("alt-left", AppCommand::NavBack)
        .bind("alt-right", AppCommand::NavForward)
        .bind("mod-n", AppCommand::NewTask)
        .bind("mod-shift-n", AppCommand::FocusQuickEntry)
        .bind("mod-f", AppCommand::FocusSearch)
        .bind("mod-shift-f", AppCommand::FocusGlobalSearch)
        .bind("mod-b", AppCommand::ToggleSidebar)
        .bind("mod-i", AppCommand::ToggleInspector)
        .bind("mod-shift-h", AppCommand::ToggleIncludeClosed)
        .bind("mod-shift-up", AppCommand::MoveTaskUp)
        .bind("mod-shift-down", AppCommand::MoveTaskDown)
        .bind("mod-]", AppCommand::IndentTask)
        .bind("mod-[", AppCommand::OutdentTask);

    if is_macos {
        keymap
            .bind("mod-r", AppCommand::Refresh)
            .bind("f5", AppCommand::Refresh)
    } else {
        keymap
            .bind("f5", AppCommand::Refresh)
            .bind("mod-r", AppCommand::Refresh)
    }
}

#[cfg(test)]
mod tests {
    use cpui::{Key, Shortcut};

    use super::{AppCommand, BuiltInView, default_keymap, default_keymap_for};

    #[test]
    fn refresh_keymap_prefers_platform_primary_key_without_alt_char_alias() {
        let mac_keys: Vec<Shortcut> = default_keymap_for(true).keys(AppCommand::Refresh).collect();
        assert_eq!(
            mac_keys,
            vec![Shortcut::command('r'), Shortcut::new(Key::F5)]
        );
        assert!(
            !mac_keys.contains(&Shortcut::new('r').alt()),
            "Alt+R must not be bound to avoid Windows TextInput character leakage"
        );

        let non_mac_keys: Vec<Shortcut> = default_keymap_for(false)
            .keys(AppCommand::Refresh)
            .collect();
        assert_eq!(
            non_mac_keys,
            vec![Shortcut::new(Key::F5), Shortcut::command('r')]
        );
        assert!(
            !non_mac_keys.contains(&Shortcut::new('r').alt()),
            "Alt+R must not be bound to avoid Windows TextInput character leakage"
        );

        let current_keys: Vec<Shortcut> = default_keymap().keys(AppCommand::Refresh).collect();
        if cfg!(target_os = "macos") {
            assert_eq!(current_keys, mac_keys);
        } else {
            assert_eq!(current_keys, non_mac_keys);
        }
    }

    #[test]
    fn view_keymap_binds_command_digits_and_alt_arrow_cycling_without_alt_char_aliases() {
        let keymap = default_keymap();
        for (digit, cmd) in [
            ('1', AppCommand::ViewInbox),
            ('2', AppCommand::ViewProjects),
            ('3', AppCommand::ViewTags),
            ('4', AppCommand::ViewFlagged),
            ('5', AppCommand::ViewForecast),
            ('6', AppCommand::ViewReview),
        ] {
            let keys: Vec<Shortcut> = keymap.keys(cmd).collect();
            assert_eq!(keys, vec![Shortcut::command(digit)]);
            assert!(
                !keys.contains(&Shortcut::new(digit).alt()),
                "Alt+{digit} must not be bound to avoid Windows TextInput character leakage"
            );
        }

        assert_eq!(
            keymap
                .keys(AppCommand::FocusGlobalSearch)
                .collect::<Vec<_>>(),
            vec![Shortcut::command('f').shift()]
        );
        assert_eq!(
            keymap.keys(AppCommand::PrevView).collect::<Vec<_>>(),
            vec![Shortcut::new(Key::Up).alt()]
        );
        assert_eq!(
            keymap.keys(AppCommand::NextView).collect::<Vec<_>>(),
            vec![Shortcut::new(Key::Down).alt()]
        );
        assert_eq!(
            keymap.keys(AppCommand::NewTask).collect::<Vec<_>>(),
            vec![Shortcut::command('n')]
        );
        assert_eq!(
            keymap.keys(AppCommand::ToggleInspector).collect::<Vec<_>>(),
            vec![Shortcut::command('i')]
        );
        assert_eq!(
            keymap.keys(AppCommand::ToggleSidebar).collect::<Vec<_>>(),
            vec![Shortcut::command('b')]
        );

        assert_eq!(BuiltInView::Inbox.prev(), BuiltInView::Review);
        assert_eq!(BuiltInView::Review.next(), BuiltInView::Inbox);
        assert_eq!(BuiltInView::Inbox.next(), BuiltInView::Projects);
        assert_eq!(BuiltInView::Projects.prev(), BuiltInView::Inbox);
        assert_eq!(BuiltInView::Tags.next(), BuiltInView::Forecast);
        assert_eq!(BuiltInView::Forecast.next(), BuiltInView::Flagged);
        assert_eq!(BuiltInView::Flagged.next(), BuiltInView::Review);
        assert_eq!(BuiltInView::Forecast.label(), "预测");
        assert_eq!(BuiltInView::Flagged.label(), "已标注");
        assert_eq!(BuiltInView::Review.label(), "检查");
    }
}
