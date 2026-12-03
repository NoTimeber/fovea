//! Built-in GTD navigation views (`F-50`) and desktop keyboard commands.

use cpui::{IconName, Keymap};
use fovea_core::WorkspaceCounts;

/// Built-in v0.1 navigation views specified by requirement `F-50`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BuiltInView {
    /// Unassigned tasks (`project_id IS NULL`).
    #[default]
    Inbox,
    /// Active projects organized by folders.
    Projects,
    /// Cross-cutting context/person/energy tags.
    Tags,
    /// Directly flagged or project-inherited flagged tasks.
    Flagged,
}

impl BuiltInView {
    /// All built-in views in sidebar display order.
    pub const ALL: [BuiltInView; 4] = [
        BuiltInView::Inbox,
        BuiltInView::Projects,
        BuiltInView::Tags,
        BuiltInView::Flagged,
    ];

    /// Returns all built-in views in display order.
    pub const fn all() -> &'static [BuiltInView] {
        &Self::ALL
    }

    /// Simplified Chinese navigation label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Inbox => "收件箱",
            Self::Projects => "项目",
            Self::Tags => "标签",
            Self::Flagged => "旗标",
        }
    }

    /// Concise header subtitle describing the view's GTD purpose.
    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::Inbox => "暂存尚未分配项目的想法与待办，稍后集中整理（v0.1 展示所有未完成任务）",
            Self::Projects => "按文件夹组织的多步骤成果，项目截止日期与旗标自动向下继承",
            Self::Tags => "按场景、人物或精力横向筛选任务，单个任务可挂多个标签",
            Self::Flagged => "集中查看自身带旗标或继承自所属项目的重点行动",
        }
    }

    /// Empty-state headline shown when no items are rendered yet.
    pub const fn empty_title(self) -> &'static str {
        match self {
            Self::Inbox => "收件箱已清空",
            Self::Projects => "暂无进行中的项目",
            Self::Tags => "暂无活跃标签",
            Self::Flagged => "暂无旗标任务",
        }
    }

    /// Empty-state guidance explaining what belongs in the current view.
    pub const fn empty_description(self) -> &'static str {
        match self {
            Self::Inbox => {
                "使用上方快速收集栏记录新事项（已支持原生中文 IME 输入），后续阶段接入任务 CRUD 后回车将直接写入本地 SQLite。"
            }
            Self::Projects => {
                "接入项目与文件夹列表后，可在此管理项目备注、推迟日期、截止日期与旗标，并向子任务传导有效属性。"
            }
            Self::Tags => {
                "接入标签管理后，可按场景或精力横向查看任务；软删除标签后仍支持重建同名活跃标签且保留合并墓碑。"
            }
            Self::Flagged => {
                "为任务或所属项目添加旗标后，所有未完成且未放弃的重点行动将自动汇总至此视图。"
            }
        }
    }

    /// Built-in CPUI stroke icon matching the view's semantics.
    pub const fn icon(self) -> IconName {
        match self {
            Self::Inbox => IconName::Inbox,
            Self::Projects => IconName::Folder,
            Self::Tags => IconName::Tag,
            Self::Flagged => IconName::Flag,
        }
    }

    /// Extracts the matching live counter from [`WorkspaceCounts`].
    pub const fn count(self, counts: &WorkspaceCounts) -> u64 {
        match self {
            Self::Inbox => counts.inbox_tasks,
            Self::Projects => counts.active_projects,
            Self::Tags => counts.active_tags,
            Self::Flagged => counts.flagged_tasks,
        }
    }

    /// Keyboard action bound to switching directly to this view.
    pub const fn command(self) -> AppCommand {
        match self {
            Self::Inbox => AppCommand::ViewInbox,
            Self::Projects => AppCommand::ViewProjects,
            Self::Tags => AppCommand::ViewTags,
            Self::Flagged => AppCommand::ViewFlagged,
        }
    }
}

cpui::actions! {
    /// Top-level keyboard and button commands for the Fovea desktop shell.
    pub enum AppCommand {
        /// Switch to the Inbox view (`Ctrl+1` / `⌘1`).
        ViewInbox = "view-inbox",
        /// Switch to the Projects view (`Ctrl+2` / `⌘2`).
        ViewProjects = "view-projects",
        /// Switch to the Tags view (`Ctrl+3` / `⌘3`).
        ViewTags = "view-tags",
        /// Switch to the Flagged view (`Ctrl+4` / `⌘4`).
        ViewFlagged = "view-flagged",
        /// Re-query workspace counts and SQLite metadata (`F5` / `Ctrl+R` / `⌘R`).
        Refresh = "refresh",
    }
}

/// Builds Fovea's default cross-platform [`Keymap`].
///
/// Uses `mod-1`..`mod-4` (`Ctrl+1..4` on Windows/Linux, `⌘1..4` on macOS) for built-in
/// view switching, and binds both `mod-r` and `f5` to manual workspace refresh with the
/// platform-idiomatic primary key listed first (`⌘R` on macOS, `F5` on Windows/Linux).
pub fn default_keymap() -> Keymap {
    default_keymap_for(cfg!(target_os = "macos"))
}

fn default_keymap_for(is_macos: bool) -> Keymap {
    let keymap = Keymap::new()
        .bind("mod-1", AppCommand::ViewInbox)
        .bind("mod-2", AppCommand::ViewProjects)
        .bind("mod-3", AppCommand::ViewTags)
        .bind("mod-4", AppCommand::ViewFlagged);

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

    use super::{AppCommand, default_keymap, default_keymap_for};

    #[test]
    fn refresh_keymap_prefers_platform_primary_key_while_keeping_both_bindings() {
        let mac_keys: Vec<Shortcut> = default_keymap_for(true).keys(AppCommand::Refresh).collect();
        assert_eq!(
            mac_keys,
            vec![Shortcut::command('r'), Shortcut::new(Key::F5)]
        );

        let non_mac_keys: Vec<Shortcut> = default_keymap_for(false)
            .keys(AppCommand::Refresh)
            .collect();
        assert_eq!(
            non_mac_keys,
            vec![Shortcut::new(Key::F5), Shortcut::command('r')]
        );

        let current_keys: Vec<Shortcut> = default_keymap().keys(AppCommand::Refresh).collect();
        if cfg!(target_os = "macos") {
            assert_eq!(current_keys, mac_keys);
        } else {
            assert_eq!(current_keys, non_mac_keys);
        }
    }
}
