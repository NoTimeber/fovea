//! Built-in GTD navigation views (`F-50`) and desktop keyboard commands.

use cpui::{Color, IconName, Keymap};
use fovea_core::{TaskViewFilter, WorkspaceCounts};

use crate::perspective_ui::{COLOR_PERSPECTIVE, COLOR_PERSPECTIVE_DARK};
use crate::theme::{
    COLOR_FLAGGED, COLOR_FORECAST, COLOR_INBOX, COLOR_PROJECTS, COLOR_REVIEW, COLOR_TAGS,
};

/// Built-in navigation views specified by requirements `F-50`, `F-51`, `F-52`, and `F-53`.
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
    /// Built-in「今天可做」and user-defined Custom Perspectives (`F-53`).
    Perspectives,
}

impl BuiltInView {
    /// All built-in views in sidebar rail display order (matching the OmniFocus 4 reference).
    pub const ALL: [BuiltInView; 7] = [
        BuiltInView::Inbox,
        BuiltInView::Projects,
        BuiltInView::Tags,
        BuiltInView::Forecast,
        BuiltInView::Flagged,
        BuiltInView::Review,
        BuiltInView::Perspectives,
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
            Self::Perspectives => "透视",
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
                Self::Perspectives => COLOR_PERSPECTIVE_DARK,
            }
        } else {
            match self {
                Self::Inbox => COLOR_INBOX,
                Self::Projects => COLOR_PROJECTS,
                Self::Tags => COLOR_TAGS,
                Self::Forecast => COLOR_FORECAST,
                Self::Flagged => COLOR_FLAGGED,
                Self::Review => COLOR_REVIEW,
                Self::Perspectives => COLOR_PERSPECTIVE,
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
            Self::Perspectives => format!("{count} 项匹配任务"),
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
            Self::Perspectives => "当前透视暂无匹配任务",
        }
    }

    /// Empty-state guidance explaining what belongs in the current view.
    pub const fn empty_description(self) -> &'static str {
        match self {
            Self::Inbox => "点击顶部「新建动作」或「快速入口」立即记录新事项。",
            Self::Projects => {
                "项目按文件夹组织多步骤成果，项目截止日期与旗标会自动向下继承至子任务。"
            }
            Self::Tags => "标签用于按场景、人物或精力横向筛选任务，单个任务可关联多个标签。",
            Self::Forecast => {
                "为任务设置截止或推迟日期后，即可在此按逾期、今日与未来日程清晰统筹安排。"
            }
            Self::Flagged => "点击任意任务右侧的旗标按钮即可将其标为重点行动并汇总至此视图。",
            Self::Review => "定期回顾活跃与搁置项目，确保每个进行中的项目都有清晰的下一步行动。",
            Self::Perspectives => {
                "内置「今天可做」与自定义透视按规则组合、分组与排序聚焦重点行动。"
            }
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
            Self::Perspectives => IconName::Layers,
        }
    }

    /// Extracts the matching live counter from [`WorkspaceCounts`].
    ///
    /// For [`Self::Perspectives`], the desktop shell supplies the cached in-memory match count of
    /// the built-in「今天可做」perspective directly, so this fallback returns `0`.
    pub const fn count(self, counts: &WorkspaceCounts) -> u64 {
        match self {
            Self::Inbox => counts.inbox_tasks,
            Self::Projects => counts.active_projects,
            Self::Tags => counts.active_tags,
            Self::Forecast => counts.forecast_due_tasks,
            Self::Flagged => counts.flagged_tasks,
            Self::Review => counts.due_review_projects,
            Self::Perspectives => 0,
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
            Self::Perspectives => 6,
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
            Self::Perspectives => AppCommand::ViewPerspectives,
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
        /// Switch to the Flagged view (`Ctrl+5` / `⌘5`, as in OmniFocus).
        ViewFlagged = "view-flagged",
        /// Switch to the Forecast view (`Ctrl+4` / `⌘4`, as in OmniFocus).
        ViewForecast = "view-forecast",
        /// Switch to the Review view (`Ctrl+6` / `⌘6`).
        ViewReview = "view-review",
        /// Switch to the Custom Perspectives view (`Ctrl+7` / `⌘7`).
        ViewPerspectives = "view-perspectives",
        /// Switch directly to the 1st pinned perspective on the left icon rail (`Ctrl+8` / `⌘8`).
        ViewPinnedPerspective1 = "view-pinned-perspective-1",
        /// Switch directly to the 2nd pinned perspective on the left icon rail (`Ctrl+9` / `⌘9`).
        ViewPinnedPerspective2 = "view-pinned-perspective-2",
        /// Switch to the previous built-in view (`Alt+Up` / `⌥↑`).
        PrevView = "prev-view",
        /// Switch to the next built-in view (`Alt+Down` / `⌥↓`).
        NextView = "next-view",
        /// Navigate backward in view history (`Alt+Left` / `⌥←`).
        NavBack = "nav-back",
        /// Navigate forward in view history (`Alt+Right` / `⌥→`).
        NavForward = "nav-forward",
        /// Create a new task in the current context (`Ctrl+N` / `⌘N`).
        NewTask = "new-task",
        /// Focus the quick-entry capture input (`Ctrl+Alt+N` / `⌥⌘N`). The system-wide hotkey
        /// (`Ctrl+Alt+Space` by default) runs the same command from any program.
        FocusQuickEntry = "focus-quick-entry",
        /// Focus the top toolbar search input (`Ctrl+F` / `⌘F`).
        FocusSearch = "focus-search",
        /// Focus the top toolbar search input in global Everywhere scope (`Ctrl+Alt+F` / `⌥⌘F`,
        /// the OmniFocus search-field chord).
        FocusGlobalSearch = "focus-global-search",
        /// Open or close the Quick Open command palette (`Ctrl+O` / `⌘O`).
        QuickOpen = "quick-open",
        /// Toggle global Focus mode or open the Focus range picker (`Ctrl+Shift+F` / `⇧⌘F` as in
        /// OmniFocus, or `Ctrl+Shift+U` / `⇧⌘U`).
        ToggleFocus = "toggle-focus",
        /// Toggle left narrow icon rail visibility (`Ctrl+B` / `⌘B`, or `Ctrl+Alt+S` / `⌥⌘S` as
        /// in OmniFocus).
        ToggleSidebar = "toggle-sidebar",
        /// Toggle right inspector panel visibility (`Ctrl+I` / `⌘I`, or `Ctrl+Alt+I` / `⌥⌘I` as
        /// in OmniFocus).
        ToggleInspector = "toggle-inspector",
        /// Cycle the view filter `Remaining -> AvailableOnly -> NextOnly -> All` (`Ctrl+Shift+H` /
        /// `⇧⌘H`).
        ToggleIncludeClosed = "toggle-include-closed",
        /// Move the currently selected task up among its siblings (`Ctrl+Shift+Up` / `⇧⌘↑`).
        MoveTaskUp = "move-task-up",
        /// Move the currently selected task down among its siblings (`Ctrl+Shift+Down` / `⇧⌘↓`).
        MoveTaskDown = "move-task-down",
        /// Indent the currently selected task beneath its preceding sibling (`Ctrl+]` / `⌘]`).
        IndentTask = "indent-task",
        /// Outdent (promote) the currently selected task one level up (`Ctrl+[` / `⌘[`).
        OutdentTask = "outdent-task",
        /// Re-query workspace counts and current view from SQLite (`F5` / `Ctrl+R` / `⌘R`).
        Refresh = "refresh",
        /// Undo the most recent structural workspace mutation (`Ctrl+Z` / `⌘Z`).
        Undo = "undo",
        /// Redo the most recently undone workspace mutation (`Ctrl+Y` / `Ctrl+Shift+Z` / `⇧⌘Z`).
        Redo = "redo",
        /// Duplicate the selected task(s) or focused project / template (`Ctrl+D` / `⌘D`, `OPT-18`).
        Duplicate = "duplicate",
        /// Immediately clean up recently completed/dropped grace-buffered items (`Ctrl+K` / `⌘K`).
        CleanUp = "clean-up",
        /// Toggle completion of the selected task (`Ctrl+Shift+K` / `⇧⌘K`).
        ToggleTaskComplete = "toggle-task-complete",
        /// Toggle the selected task's flag, or the shown project's flag when no task is selected
        /// (`Ctrl+Shift+L` / `⇧⌘L`).
        ToggleFlag = "toggle-flag",
        /// Create a subtask beneath the selected task (`Ctrl+Shift+]` / `⇧⌘]`).
        AddSubtask = "add-subtask",
        /// Focus the inspector title of the selected task or shown project, or rename the selected
        /// folder or tag in its outline (`F2`).
        EditTitle = "edit-title",
        /// Select the previous row of the Projects, Tags, or Review outline (`Ctrl+Up` / `⌘↑`).
        PrevOutlineItem = "prev-outline-item",
        /// Select the next row of the Projects, Tags, or Review outline (`Ctrl+Down` / `⌘↓`).
        NextOutlineItem = "next-outline-item",
        /// Open the outline editor for a new project (`Ctrl+Shift+N` / `⇧⌘N` as in OmniFocus, or
        /// `Ctrl+Shift+P` / `⇧⌘P`).
        NewProject = "new-project",
        /// Open the outline editor for a new folder (`Ctrl+Shift+D` / `⇧⌘D`).
        NewFolder = "new-folder",
        /// Open the outline editor for a new root tag (`Ctrl+Shift+T` / `⇧⌘T`).
        NewTag = "new-tag",
        /// Open the visual custom perspective rule editor (`Ctrl+Shift+O` / `⇧⌘O`).
        NewPerspective = "new-perspective",
        /// Mark the project shown in the Review view as reviewed (`Ctrl+Shift+R` / `⇧⌘R`).
        MarkReviewed = "mark-reviewed",
        /// Ask where to save a JSON export of all data (`Ctrl+Shift+E` / `⇧⌘E`).
        ExportData = "export-data",
        /// Ask which JSON export to import and merge (`Ctrl+Shift+I` / `⇧⌘I`).
        ImportData = "import-data",
        /// Open the structured Markdown / TaskPaper outline batch import modal (`Ctrl+Shift+V` / `⇧⌘V`, `OPT-21`).
        ImportStructuredOutline = "import-structured-outline",
        /// Show or hide the keyboard shortcut reference (`F1` / `Ctrl+/` / `⌘/`).
        ShowShortcuts = "show-shortcuts",
        /// Open or close the topbar Preferences panel (`Ctrl+,` / `⌘,`).
        OpenPreferences = "open-preferences",
    }
}

/// Area of the shortcut reference a binding is listed under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShortcutGroup {
    /// View switching, history, and search.
    Navigation,
    /// Creating actions, subtasks, projects, folders, and tags.
    Create,
    /// Operations on the selected task.
    Task,
    /// The Projects, Tags, and Review outlines.
    Outline,
    /// Panels, filtering, refresh, and help.
    Window,
    /// JSON export and import.
    Data,
    /// Focus movement and the keys every widget understands.
    General,
}

impl ShortcutGroup {
    /// Every group in the order the shortcut reference shows them.
    pub const ALL: [ShortcutGroup; 7] = [
        ShortcutGroup::Navigation,
        ShortcutGroup::Create,
        ShortcutGroup::Task,
        ShortcutGroup::Outline,
        ShortcutGroup::Window,
        ShortcutGroup::Data,
        ShortcutGroup::General,
    ];

    /// Simplified Chinese heading of the group.
    pub const fn title(self) -> &'static str {
        match self {
            Self::Navigation => "视图与导航",
            Self::Create => "新建与收集",
            Self::Task => "选中的任务",
            Self::Outline => "项目、标签、检查与透视",
            Self::Window => "面板与显示",
            Self::Data => "数据",
            Self::General => "通用按键",
        }
    }
}

/// One line of keyboard metadata: either a rebindable [`AppCommand`] or a key the shell reads
/// directly.
///
/// [`SHORTCUT_SPECS`] is the single source of both [`default_keymap`] and the in-app shortcut
/// reference, so the two cannot disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShortcutSpec {
    /// Area of the shortcut reference the line belongs to.
    pub group: ShortcutGroup,
    /// Simplified Chinese description shown in the shortcut reference.
    pub description: &'static str,
    /// The keymap command, or `None` for a fixed key read with `Ui::key_pressed`.
    pub command: Option<AppCommand>,
    /// Keys in [`cpui::Shortcut::parse`] syntax, in the order bound and shown on Windows and
    /// Linux. `mod` is `Ctrl` there and `⌘` on macOS.
    pub keys: &'static [&'static str],
    /// The same keys in macOS order, when the platform-idiomatic key comes first there.
    pub mac_keys: Option<&'static [&'static str]>,
}

impl ShortcutSpec {
    const fn command(
        group: ShortcutGroup,
        command: AppCommand,
        keys: &'static [&'static str],
        description: &'static str,
    ) -> Self {
        Self {
            group,
            description,
            command: Some(command),
            keys,
            mac_keys: None,
        }
    }

    const fn fixed(
        group: ShortcutGroup,
        keys: &'static [&'static str],
        description: &'static str,
    ) -> Self {
        Self {
            group,
            description,
            command: None,
            keys,
            mac_keys: None,
        }
    }

    const fn mac_order(mut self, mac_keys: &'static [&'static str]) -> Self {
        self.mac_keys = Some(mac_keys);
        self
    }

    /// Keys of this line on the given platform, in binding order.
    pub const fn keys_for(&self, is_macos: bool) -> &'static [&'static str] {
        match self.mac_keys {
            Some(mac_keys) if is_macos => mac_keys,
            _ => self.keys,
        }
    }
}

/// Every keyboard binding of the desktop shell, grouped and ordered as the shortcut reference
/// lists them.
///
/// Rules every key here follows (enforced by the tests below):
/// - No printable `Alt+<char>` without `mod`: Windows `winit` also types the character into a
///   focused `TextInput` in the same frame.
/// - `mod-alt-<char>` only for the few chords OmniFocus writes `⌥⌘<char>` (the test list
///   `MOD_ALT_CHORDS`). They do not get in the way of `AltGr` text: CPUI matches modifiers
///   exactly and types nothing while `Ctrl` is held, and `winit` reports a real `AltGr` press
///   (right `Alt` on a layout that has `AltGr`) with neither `Ctrl` nor `Alt`, so an `AltGr`
///   character such as `ń` or `@` arrives as plain text that the focused `TextInput` claims.
///   Only left `Ctrl+Alt` runs the command, a combination CPUI never typed a character for.
/// - A character key always carries `mod`, so typing never triggers a command. Unmodified named
///   keys are either function keys, which type nothing, or fixed keys that a focused text input
///   claims (`Delete`, arrows) and the shell therefore only sees outside text inputs.
/// - Nothing CPUI text editing, Windows, or common Chinese IMEs already use: `mod-a`/`c`/`x`/`v`,
///   `mod-left`/`right` (word movement), `Ctrl+Space`, `Shift+Space`, and `Ctrl+.` (IME mode and
///   punctuation switches). Global `mod-z` / `mod-y` / `mod-shift-z` (Undo / Redo) are routed only
///   when no text editor holds focus via [`crate::undo::should_route_global_undo_shortcut`].
/// - No `mod-enter` or `mod-space` chords: CPUI also reports the bare `Enter`/`Space`, which
///   would activate whichever button holds focus.
pub const SHORTCUT_SPECS: &[ShortcutSpec] = &[
    // 视图与导航
    ShortcutSpec::command(
        ShortcutGroup::Navigation,
        AppCommand::ViewInbox,
        &["mod-1"],
        "切换到收件箱",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Navigation,
        AppCommand::ViewProjects,
        &["mod-2"],
        "切换到项目",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Navigation,
        AppCommand::ViewTags,
        &["mod-3"],
        "切换到标签",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Navigation,
        AppCommand::ViewForecast,
        &["mod-4"],
        "切换到预测",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Navigation,
        AppCommand::ViewFlagged,
        &["mod-5"],
        "切换到已标注",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Navigation,
        AppCommand::ViewReview,
        &["mod-6"],
        "切换到检查",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Navigation,
        AppCommand::ViewPerspectives,
        &["mod-7"],
        "切换到透视",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Navigation,
        AppCommand::ViewPinnedPerspective1,
        &["mod-8"],
        "切换到左侧第 1 个固定透视",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Navigation,
        AppCommand::ViewPinnedPerspective2,
        &["mod-9"],
        "切换到左侧第 2 个固定透视",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Navigation,
        AppCommand::PrevView,
        &["alt-up"],
        "切换到上一个视图",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Navigation,
        AppCommand::NextView,
        &["alt-down"],
        "切换到下一个视图",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Navigation,
        AppCommand::NavBack,
        &["alt-left"],
        "视图历史后退",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Navigation,
        AppCommand::NavForward,
        &["alt-right"],
        "视图历史前进",
    ),
    ShortcutSpec::fixed(
        ShortcutGroup::Navigation,
        &["up", "down", "home", "end"],
        "左侧图标轨获得焦点时切换视图",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Navigation,
        AppCommand::FocusSearch,
        &["mod-f"],
        "聚焦搜索框（搜索当前视图）",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Navigation,
        AppCommand::FocusGlobalSearch,
        &["mod-alt-f"],
        "聚焦搜索框并搜索全部内容",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Navigation,
        AppCommand::QuickOpen,
        &["mod-o"],
        "打开快速跳转面板（项目 / 标签 / 文件夹 / 透视）",
    ),
    // 新建与收集
    ShortcutSpec::command(
        ShortcutGroup::Create,
        AppCommand::NewTask,
        &["mod-n"],
        "在当前视图新建动作",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Create,
        AppCommand::FocusQuickEntry,
        &["mod-alt-n"],
        "打开收件箱快速入口",
    ),
    ShortcutSpec::fixed(
        ShortcutGroup::Create,
        &["mod-enter", "shift-enter"],
        "快速入口中保存并继续录入下一条",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Create,
        AppCommand::AddSubtask,
        &["mod-shift-]"],
        "为选中任务新建子动作",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Create,
        AppCommand::NewProject,
        &["mod-shift-n", "mod-shift-p"],
        "新建项目（转到项目视图）",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Create,
        AppCommand::NewFolder,
        &["mod-shift-d"],
        "新建文件夹（转到项目视图）",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Create,
        AppCommand::NewTag,
        &["mod-shift-t"],
        "新建根标签（转到标签视图）",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Create,
        AppCommand::NewPerspective,
        &["mod-shift-o"],
        "新建自定义透视（打开规则编辑器）",
    ),
    // 选中的任务
    ShortcutSpec::fixed(
        ShortcutGroup::Task,
        &["up", "down"],
        "选择上一条 / 下一条任务",
    ),
    ShortcutSpec::fixed(
        ShortcutGroup::Task,
        &["shift-up", "shift-down"],
        "向上 / 向下扩展任务选区",
    ),
    ShortcutSpec::fixed(ShortcutGroup::Task, &["mod-a"], "全选当前视图中的任务"),
    ShortcutSpec::fixed(
        ShortcutGroup::Task,
        &["left", "right"],
        "折叠 / 展开子任务组或在父子任务间跳转",
    ),
    ShortcutSpec::fixed(
        ShortcutGroup::Task,
        &["enter", "shift-enter"],
        "在选中任务的下方 / 上方新建动作",
    ),
    ShortcutSpec::fixed(ShortcutGroup::Task, &["space"], "切换选中任务的完成状态"),
    ShortcutSpec::fixed(
        ShortcutGroup::Task,
        &["tab", "shift-tab"],
        "行内编辑时移到下一个 / 上一个字段",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Task,
        AppCommand::ToggleTaskComplete,
        &["mod-shift-k"],
        "完成或恢复选中任务",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Task,
        AppCommand::Duplicate,
        &["mod-d"],
        "复制选中的任务或项目副本（搁置模板自动实例化为活跃项目）",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Task,
        AppCommand::CleanUp,
        &["mod-k"],
        "立即清理已完成/已放弃的缓冲项",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Task,
        AppCommand::Undo,
        &["mod-z"],
        "撤销上一步操作（非文本输入焦点时生效）",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Task,
        AppCommand::Redo,
        &["mod-y", "mod-shift-z"],
        "重做上一步撤销的操作（非文本输入焦点时生效）",
    )
    .mac_order(&["mod-shift-z", "mod-y"]),
    ShortcutSpec::command(
        ShortcutGroup::Task,
        AppCommand::ToggleFlag,
        &["mod-shift-l"],
        "切换旗标（未选中任务时作用于当前项目）",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Task,
        AppCommand::EditTitle,
        &["f2"],
        "原地编辑任务标题（项目在检查器中，文件夹与标签在大纲中重命名）",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Task,
        AppCommand::MoveTaskUp,
        &["mod-shift-up"],
        "在同级中上移任务",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Task,
        AppCommand::MoveTaskDown,
        &["mod-shift-down"],
        "在同级中下移任务",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Task,
        AppCommand::IndentTask,
        &["mod-]"],
        "缩进为上一条同级任务的子动作",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Task,
        AppCommand::OutdentTask,
        &["mod-["],
        "提升一个层级",
    ),
    ShortcutSpec::fixed(ShortcutGroup::Task, &["delete"], "删除选中任务"),
    // 项目、标签、检查与透视
    ShortcutSpec::command(
        ShortcutGroup::Outline,
        AppCommand::PrevOutlineItem,
        &["mod-up"],
        "选择大纲中的上一项（项目、标签、检查、透视视图）",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Outline,
        AppCommand::NextOutlineItem,
        &["mod-down"],
        "选择大纲中的下一项（项目、标签、检查、透视视图）",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Outline,
        AppCommand::MarkReviewed,
        &["mod-shift-r"],
        "将检查视图中的当前项目标记为已检查",
    ),
    // 面板与显示
    ShortcutSpec::command(
        ShortcutGroup::Window,
        AppCommand::ToggleSidebar,
        &["mod-b", "mod-alt-s"],
        "显示或隐藏左侧边栏",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Window,
        AppCommand::ToggleInspector,
        &["mod-i", "mod-alt-i"],
        "显示或隐藏右侧检查器",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Window,
        AppCommand::ToggleIncludeClosed,
        &["mod-shift-h"],
        "循环切换显示过滤（剩余 / 可执行 / 下一步 / 全部）",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Window,
        AppCommand::ToggleFocus,
        &["mod-shift-f", "mod-shift-u"],
        "开启或关闭全局聚焦范围选择器（已聚焦时可快速调整或退出）",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Window,
        AppCommand::Refresh,
        &["f5", "mod-r"],
        "刷新工作区",
    )
    .mac_order(&["mod-r", "f5"]),
    ShortcutSpec::command(
        ShortcutGroup::Window,
        AppCommand::OpenPreferences,
        &["mod-,"],
        "打开或关闭偏好设置面板",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Window,
        AppCommand::ShowShortcuts,
        &["f1", "mod-/"],
        "显示或关闭本快捷键参考",
    )
    .mac_order(&["mod-/", "f1"]),
    // 数据
    ShortcutSpec::command(
        ShortcutGroup::Data,
        AppCommand::ExportData,
        &["mod-shift-e"],
        "导出全部数据为 JSON 文件…",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Data,
        AppCommand::ImportData,
        &["mod-shift-i"],
        "从 JSON 文件导入并合并…",
    ),
    ShortcutSpec::command(
        ShortcutGroup::Data,
        AppCommand::ImportStructuredOutline,
        &["mod-shift-v"],
        "批量粘贴导入大纲清单（Markdown / TaskPaper）…",
    ),
    // 通用按键
    ShortcutSpec::fixed(
        ShortcutGroup::General,
        &["escape"],
        "关闭弹出层，退出快速入口、取消行内编辑或清除搜索",
    ),
    ShortcutSpec::fixed(
        ShortcutGroup::General,
        &["tab", "shift-tab"],
        "在按钮与输入框之间移动焦点",
    ),
    ShortcutSpec::fixed(
        ShortcutGroup::General,
        &["space", "enter"],
        "按下获得焦点的按钮；在输入框中按 Enter 提交",
    ),
];

/// Returns the metadata line of `command` in [`SHORTCUT_SPECS`].
pub fn command_spec(command: AppCommand) -> Option<&'static ShortcutSpec> {
    SHORTCUT_SPECS
        .iter()
        .find(|spec| spec.command == Some(command))
}

/// Builds Fovea's default cross-platform [`Keymap`] from [`SHORTCUT_SPECS`].
///
/// `mod` is `Ctrl` on Windows/Linux and `⌘` on macOS; commands with several keys list the
/// platform-idiomatic one first (`F5` before `Ctrl+R` for refresh on Windows/Linux, `⌘R` first on
/// macOS) because tooltips show the first key. See [`SHORTCUT_SPECS`] for the rules every binding
/// follows, such as never binding printable `Alt+<char>` keys, which Windows `winit` also types
/// into a focused `TextInput`.
pub fn default_keymap() -> Keymap {
    default_keymap_for(cfg!(target_os = "macos"))
}

fn default_keymap_for(is_macos: bool) -> Keymap {
    SHORTCUT_SPECS.iter().fold(Keymap::new(), |keymap, spec| {
        let Some(command) = spec.command else {
            return keymap;
        };
        spec.keys_for(is_macos)
            .iter()
            .fold(keymap, |keymap, key| keymap.bind(key, command))
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use cpui::{Action, Key, KeyCode, Mods, Shortcut};

    use super::{
        AppCommand, BuiltInView, SHORTCUT_SPECS, ShortcutGroup, command_spec, default_keymap,
        default_keymap_for,
    };

    /// The only `mod-alt-<char>` chords a command may use: the Windows and Linux form of the
    /// OmniFocus `⌥⌘F` (search field), `⌥⌘I` (inspector) and `⌥⌘S` (sidebar) chords, plus
    /// `mod-alt-n` for in-window Quick Entry next to its system-wide `Ctrl+Alt+Space`.
    ///
    /// `Ctrl+Alt` is how Windows spells `AltGr`. See [`SHORTCUT_SPECS`] for why these stay clear
    /// of `AltGr` text entry before adding another one.
    const MOD_ALT_CHORDS: &[&str] = &["mod-alt-f", "mod-alt-n", "mod-alt-i", "mod-alt-s"];

    /// Every command `shortcut` is bound to in `keymap`.
    fn commands_bound_to(keymap: &cpui::Keymap, shortcut: Shortcut) -> Vec<AppCommand> {
        AppCommand::all()
            .iter()
            .copied()
            .filter(|&command| keymap.keys(command).any(|key| key == shortcut))
            .collect()
    }

    #[test]
    fn omnifocus_chords_reach_their_commands_and_displaced_keys_moved_with_them() {
        for is_macos in [false, true] {
            let keymap = default_keymap_for(is_macos);
            for (key, command) in [
                // Views follow the rail: Forecast before Flagged.
                ("mod-4", AppCommand::ViewForecast),
                ("mod-5", AppCommand::ViewFlagged),
                // New Project took over `mod-shift-n`; in-window Quick Entry moved off it.
                ("mod-shift-n", AppCommand::NewProject),
                ("mod-shift-p", AppCommand::NewProject),
                ("mod-alt-n", AppCommand::FocusQuickEntry),
                // Focus took over `mod-shift-f`; global search moved to the search-field chord.
                ("mod-shift-f", AppCommand::ToggleFocus),
                ("mod-shift-u", AppCommand::ToggleFocus),
                ("mod-alt-f", AppCommand::FocusGlobalSearch),
                ("mod-f", AppCommand::FocusSearch),
                // Inspector and sidebar keep their keys and gain the OmniFocus ones.
                ("mod-i", AppCommand::ToggleInspector),
                ("mod-alt-i", AppCommand::ToggleInspector),
                ("mod-b", AppCommand::ToggleSidebar),
                ("mod-alt-s", AppCommand::ToggleSidebar),
            ] {
                let shortcut = Shortcut::parse(key).expect("key spec parses");
                assert_eq!(
                    commands_bound_to(&keymap, shortcut),
                    vec![command],
                    "`{key}` (macOS = {is_macos})"
                );
            }

            // Tooltips name the first key: the OmniFocus one where it replaced Fovea's own.
            assert_eq!(
                keymap.keys(AppCommand::NewProject).next(),
                Some(Shortcut::command('n').shift())
            );
            assert_eq!(
                keymap.keys(AppCommand::ToggleFocus).next(),
                Some(Shortcut::command('f').shift())
            );
            assert_eq!(
                keymap.keys(AppCommand::ToggleInspector).next(),
                Some(Shortcut::command('i'))
            );
            assert_eq!(
                keymap.keys(AppCommand::ToggleSidebar).next(),
                Some(Shortcut::command('b'))
            );

            // Every allowed `mod-alt-<char>` chord is in use, and is exactly `mod` + `Alt`.
            for key in MOD_ALT_CHORDS {
                let shortcut = Shortcut::parse(key).expect("chord parses");
                assert!(
                    shortcut.mods.alt
                        && !shortcut.mods.shift
                        && (shortcut.mods.ctrl || shortcut.mods.cmd),
                    "`{key}` must be mod-alt-<char>"
                );
                assert!(matches!(shortcut.key, KeyCode::Char(_)), "`{key}`");
                assert_eq!(
                    commands_bound_to(&keymap, shortcut).len(),
                    1,
                    "`{key}` is allowed but not bound to exactly one command"
                );
            }
        }
    }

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
            ('4', AppCommand::ViewForecast),
            ('5', AppCommand::ViewFlagged),
            ('6', AppCommand::ViewReview),
            ('7', AppCommand::ViewPerspectives),
        ] {
            let keys: Vec<Shortcut> = keymap.keys(cmd).collect();
            assert_eq!(keys, vec![Shortcut::command(digit)]);
            assert!(
                !keys.contains(&Shortcut::new(digit).alt()),
                "Alt+{digit} must not be bound to avoid Windows TextInput character leakage"
            );
        }

        // The digits follow the rail order, as in OmniFocus (`⌘4` Forecast, `⌘5` Flagged).
        for (index, view) in BuiltInView::ALL.iter().enumerate() {
            let digit = char::from_digit(index as u32 + 1, 10).expect("seven views");
            assert_eq!(
                keymap.keys(view.command()).collect::<Vec<_>>(),
                vec![Shortcut::command(digit)],
                "{view:?} must be on Ctrl+{digit}"
            );
        }

        assert_eq!(
            keymap
                .keys(AppCommand::FocusGlobalSearch)
                .collect::<Vec<_>>(),
            vec![Shortcut::command('f').alt()]
        );
        assert_eq!(
            keymap.keys(AppCommand::FocusSearch).collect::<Vec<_>>(),
            vec![Shortcut::command('f')]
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
            vec![Shortcut::command('i'), Shortcut::command('i').alt()]
        );
        assert_eq!(
            keymap.keys(AppCommand::ToggleSidebar).collect::<Vec<_>>(),
            vec![Shortcut::command('b'), Shortcut::command('s').alt()]
        );

        assert_eq!(BuiltInView::Inbox.prev(), BuiltInView::Perspectives);
        assert_eq!(BuiltInView::Perspectives.next(), BuiltInView::Inbox);
        assert_eq!(BuiltInView::Review.next(), BuiltInView::Perspectives);
        assert_eq!(BuiltInView::Perspectives.prev(), BuiltInView::Review);
        assert_eq!(BuiltInView::Inbox.next(), BuiltInView::Projects);
        assert_eq!(BuiltInView::Projects.prev(), BuiltInView::Inbox);
        assert_eq!(BuiltInView::Tags.next(), BuiltInView::Forecast);
        assert_eq!(BuiltInView::Forecast.next(), BuiltInView::Flagged);
        assert_eq!(BuiltInView::Flagged.next(), BuiltInView::Review);
        assert_eq!(BuiltInView::Forecast.label(), "预测");
        assert_eq!(BuiltInView::Flagged.label(), "已标注");
        assert_eq!(BuiltInView::Review.label(), "检查");
        assert_eq!(BuiltInView::Perspectives.label(), "透视");
    }

    /// The documented Windows/Linux bindings of every command, in binding order.
    ///
    /// Written out by hand rather than derived from `SHORTCUT_SPECS`, so changing a key fails
    /// here and prompts updating the README table this mirrors.
    fn documented_bindings() -> Vec<(AppCommand, Vec<Shortcut>)> {
        vec![
            (AppCommand::ViewInbox, vec![Shortcut::command('1')]),
            (AppCommand::ViewProjects, vec![Shortcut::command('2')]),
            (AppCommand::ViewTags, vec![Shortcut::command('3')]),
            (AppCommand::ViewForecast, vec![Shortcut::command('4')]),
            (AppCommand::ViewFlagged, vec![Shortcut::command('5')]),
            (AppCommand::ViewReview, vec![Shortcut::command('6')]),
            (AppCommand::ViewPerspectives, vec![Shortcut::command('7')]),
            (
                AppCommand::ViewPinnedPerspective1,
                vec![Shortcut::command('8')],
            ),
            (
                AppCommand::ViewPinnedPerspective2,
                vec![Shortcut::command('9')],
            ),
            (AppCommand::PrevView, vec![Shortcut::new(Key::Up).alt()]),
            (AppCommand::NextView, vec![Shortcut::new(Key::Down).alt()]),
            (AppCommand::NavBack, vec![Shortcut::new(Key::Left).alt()]),
            (
                AppCommand::NavForward,
                vec![Shortcut::new(Key::Right).alt()],
            ),
            (AppCommand::NewTask, vec![Shortcut::command('n')]),
            (
                AppCommand::FocusQuickEntry,
                vec![Shortcut::command('n').alt()],
            ),
            (AppCommand::FocusSearch, vec![Shortcut::command('f')]),
            (
                AppCommand::FocusGlobalSearch,
                vec![Shortcut::command('f').alt()],
            ),
            (AppCommand::QuickOpen, vec![Shortcut::command('o')]),
            (
                AppCommand::ToggleFocus,
                vec![
                    Shortcut::command('f').shift(),
                    Shortcut::command('u').shift(),
                ],
            ),
            (
                AppCommand::ToggleSidebar,
                vec![Shortcut::command('b'), Shortcut::command('s').alt()],
            ),
            (
                AppCommand::ToggleInspector,
                vec![Shortcut::command('i'), Shortcut::command('i').alt()],
            ),
            (
                AppCommand::ToggleIncludeClosed,
                vec![Shortcut::command('h').shift()],
            ),
            (
                AppCommand::MoveTaskUp,
                vec![Shortcut::command(Key::Up).shift()],
            ),
            (
                AppCommand::MoveTaskDown,
                vec![Shortcut::command(Key::Down).shift()],
            ),
            (AppCommand::IndentTask, vec![Shortcut::command(']')]),
            (AppCommand::OutdentTask, vec![Shortcut::command('[')]),
            (
                AppCommand::Refresh,
                vec![Shortcut::new(Key::F5), Shortcut::command('r')],
            ),
            (AppCommand::Undo, vec![Shortcut::command('z')]),
            (
                AppCommand::Redo,
                vec![Shortcut::command('y'), Shortcut::command('z').shift()],
            ),
            (AppCommand::CleanUp, vec![Shortcut::command('k')]),
            (
                AppCommand::ToggleTaskComplete,
                vec![Shortcut::command('k').shift()],
            ),
            (AppCommand::ToggleFlag, vec![Shortcut::command('l').shift()]),
            (AppCommand::AddSubtask, vec![Shortcut::command(']').shift()]),
            (AppCommand::EditTitle, vec![Shortcut::new(Key::F2)]),
            (
                AppCommand::PrevOutlineItem,
                vec![Shortcut::command(Key::Up)],
            ),
            (
                AppCommand::NextOutlineItem,
                vec![Shortcut::command(Key::Down)],
            ),
            (
                AppCommand::NewProject,
                vec![
                    Shortcut::command('n').shift(),
                    Shortcut::command('p').shift(),
                ],
            ),
            (AppCommand::NewFolder, vec![Shortcut::command('d').shift()]),
            (AppCommand::NewTag, vec![Shortcut::command('t').shift()]),
            (
                AppCommand::NewPerspective,
                vec![Shortcut::command('o').shift()],
            ),
            (
                AppCommand::MarkReviewed,
                vec![Shortcut::command('r').shift()],
            ),
            (AppCommand::ExportData, vec![Shortcut::command('e').shift()]),
            (AppCommand::ImportData, vec![Shortcut::command('i').shift()]),
            (
                AppCommand::ImportStructuredOutline,
                vec![Shortcut::command('v').shift()],
            ),
            (AppCommand::Duplicate, vec![Shortcut::command('d')]),
            (
                AppCommand::ShowShortcuts,
                vec![Shortcut::new(Key::F1), Shortcut::command('/')],
            ),
            (AppCommand::OpenPreferences, vec![Shortcut::command(',')]),
        ]
    }

    /// The documented macOS bindings: the same keys, with `⌘R` and `⌘/` listed first.
    fn documented_mac_bindings() -> Vec<(AppCommand, Vec<Shortcut>)> {
        documented_bindings()
            .into_iter()
            .map(|(command, keys)| match command {
                AppCommand::Refresh => (
                    command,
                    vec![Shortcut::command('r'), Shortcut::new(Key::F5)],
                ),
                AppCommand::ShowShortcuts => (
                    command,
                    vec![Shortcut::command('/'), Shortcut::new(Key::F1)],
                ),
                AppCommand::Redo => (
                    command,
                    vec![Shortcut::command('z').shift(), Shortcut::command('y')],
                ),
                _ => (command, keys),
            })
            .collect()
    }

    #[test]
    fn keymap_binds_exactly_the_documented_keys_of_every_command_on_both_platforms() {
        let documented = documented_bindings();
        for &command in AppCommand::all() {
            let entries = documented.iter().filter(|(c, _)| *c == command).count();
            assert_eq!(entries, 1, "{command:?} must be documented exactly once");
        }

        for (is_macos, expected) in [
            (false, documented_bindings()),
            (true, documented_mac_bindings()),
        ] {
            let keymap = default_keymap_for(is_macos);
            for (command, keys) in expected {
                let bound: Vec<Shortcut> = keymap.keys(command).collect();
                assert_eq!(
                    bound, keys,
                    "{command:?} has undocumented bindings (macOS = {is_macos})"
                );
            }
        }

        let current = default_keymap();
        let expected = if cfg!(target_os = "macos") {
            documented_mac_bindings()
        } else {
            documented_bindings()
        };
        for (command, keys) in expected {
            assert_eq!(current.keys(command).collect::<Vec<_>>(), keys);
        }
    }

    #[test]
    fn every_binding_types_nothing_and_avoids_alt_chars_and_reserved_chords() {
        let reserved: Vec<Shortcut> = [
            // CPUI text editing keys that must stay reserved exclusively for text inputs.
            "mod-a",
            "mod-c",
            "mod-x",
            "mod-v",
            "mod-left",
            "mod-right",
            "mod-backspace",
            "mod-delete",
            // IME mode, full-width, and punctuation switches on Windows.
            "ctrl-space",
            "shift-space",
            "ctrl-.",
            // Window management on Windows and macOS.
            "alt-f4",
            "alt-space",
            "mod-q",
            "mod-w",
            "mod-h",
            "mod-m",
        ]
        .iter()
        .map(|spec| Shortcut::parse(spec).expect("reserved key spec parses"))
        .collect();

        for is_macos in [false, true] {
            for spec in SHORTCUT_SPECS {
                for key in spec.keys_for(is_macos) {
                    let shortcut = Shortcut::parse(key)
                        .unwrap_or_else(|| panic!("`{key}` of {:?} must parse", spec.command));
                    let Some(command) = spec.command else {
                        continue;
                    };
                    let has_command_mod = shortcut.mods.ctrl || shortcut.mods.cmd;
                    match shortcut.key {
                        KeyCode::Char(c) => {
                            assert!(
                                has_command_mod,
                                "`{key}` ({command:?}) would trigger while typing; Alt+{c} \
                                 alone also types text on Windows"
                            );
                            assert!(
                                !shortcut.mods.alt || MOD_ALT_CHORDS.contains(key),
                                "`{key}` ({command:?}): Ctrl+Alt+{c} is the AltGr chord of many \
                                 layouts; add it to MOD_ALT_CHORDS only for an OmniFocus ⌥⌘ chord"
                            );
                        }
                        KeyCode::Named(named) => {
                            let function_key = matches!(
                                named,
                                Key::F1
                                    | Key::F2
                                    | Key::F3
                                    | Key::F4
                                    | Key::F5
                                    | Key::F6
                                    | Key::F7
                                    | Key::F8
                                    | Key::F9
                                    | Key::F10
                                    | Key::F11
                                    | Key::F12
                            );
                            assert!(
                                function_key || shortcut.mods != Mods::default(),
                                "unmodified `{key}` ({command:?}) is a typing or editing key"
                            );
                            assert!(
                                !matches!(named, Key::Enter | Key::Space | Key::Tab),
                                "`{key}` ({command:?}) also reports the bare key, which \
                                 activates the focused button or moves focus"
                            );
                        }
                    }
                    assert!(
                        !reserved.contains(&shortcut),
                        "`{key}` ({command:?}) is reserved by text editing, an IME, or the OS"
                    );
                }
            }
        }
    }

    #[test]
    fn no_key_is_shared_and_every_command_has_exactly_one_reference_line() {
        for is_macos in [false, true] {
            let mut owners: HashMap<Shortcut, AppCommand> = HashMap::new();
            for spec in SHORTCUT_SPECS {
                let Some(command) = spec.command else {
                    continue;
                };
                for key in spec.keys_for(is_macos) {
                    let shortcut = Shortcut::parse(key).expect("key spec parses");
                    if let Some(other) = owners.insert(shortcut, command) {
                        panic!("`{key}` is bound to both {other:?} and {command:?}");
                    }
                }
            }
            // Keys the shell reads directly must never also be keymap bindings.
            for spec in SHORTCUT_SPECS.iter().filter(|spec| spec.command.is_none()) {
                for key in spec.keys_for(is_macos) {
                    let shortcut = Shortcut::parse(key).expect("fixed key spec parses");
                    assert!(
                        !owners.contains_key(&shortcut),
                        "fixed key `{key}` is also bound to {:?}",
                        owners.get(&shortcut)
                    );
                }
            }
            let keymap = default_keymap_for(is_macos);
            let bound: usize = AppCommand::all()
                .iter()
                .map(|&command| keymap.keys(command).count())
                .sum();
            assert_eq!(bound, owners.len(), "keymap and specs disagree");
        }

        for &command in AppCommand::all() {
            let lines = SHORTCUT_SPECS
                .iter()
                .filter(|spec| spec.command == Some(command))
                .count();
            assert_eq!(lines, 1, "{command:?} needs exactly one reference line");
            assert_eq!(
                command_spec(command).and_then(|spec| spec.command),
                Some(command)
            );
        }

        let mut seen_groups = HashSet::new();
        for spec in SHORTCUT_SPECS {
            assert!(!spec.description.trim().is_empty());
            assert!(!spec.keys.is_empty(), "{:?} has no keys", spec.description);
            if let Some(mac_keys) = spec.mac_keys {
                let mut mac_sorted = mac_keys.to_vec();
                let mut sorted = spec.keys.to_vec();
                mac_sorted.sort_unstable();
                sorted.sort_unstable();
                assert_eq!(mac_sorted, sorted, "macOS may only reorder keys");
            }
            assert!(ShortcutGroup::ALL.contains(&spec.group));
            seen_groups.insert(spec.group);
        }
        assert_eq!(
            seen_groups.len(),
            ShortcutGroup::ALL.len(),
            "every group must list at least one key"
        );
    }
}
