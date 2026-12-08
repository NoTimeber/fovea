//! OmniFocus 4-inspired `Ctrl+O` / `Cmd+O` Quick Open command palette (`OPT-13`).
//!
//! Purely in-memory (**zero SQLite I/O**) navigation index, multi-token relevance ranker,
//! state machine, and centered CPUI floating overlay modal covering all 5 GTD navigation
//! destinations:
//!
//! - **Built-in views** (`BuiltInView`): 收件箱、项目、标签、预测、已标注、检查、透视
//!   (with built-in English aliases such as `inbox`, `projects`, `tags`, `forecast`,
//!   `flagged`, `review`, `perspectives`).
//! - **Perspectives** (`PerspectiveSelection`): pinned built-in「今天可做」plus all custom
//!   perspectives.
//! - **Projects**: ancestor folder breadcrumb path (e.g. `工作 / Q4 冲刺`), lifecycle status
//!   badge, flag indicator, and remaining task count.
//! - **Folders**: ancestor folder breadcrumb path and recursive contained project count.
//! - **Tags**: parent-child hierarchy path (e.g. `场景 / 办公室`), on-hold badge, and active
//!   task count.
//!
//! Design guarantees for CPUI 0.1.3:
//! - **Zero closed overhead**: when `!state.is_open`, zero nodes or overlays are declared and
//!   resting frames keep `repaint == false`.
//! - **Zero open idle churn**: when open with no input, 30 consecutive static frames keep
//!   `repaint == false`.
//! - **Viewport & 150% HiDPI safety**: centered upper-stage card and all row labels/pills stay
//!   strictly bounded inside logical viewport dimensions with UTF-8 safe ellipsis truncation.

use std::collections::{HashMap, HashSet};

use cpui::accesskit::Role;
use cpui::{Color, CursorIcon, Font, FontWeight, IconName, Key, Place, Rect, Response, Sizing, Ui};
use fovea_core::{
    DOABLE_TODAY_TITLE, Folder, Perspective, ProjectStatus, ProjectSummary, TagStatus, TagSummary,
    WorkspaceCounts,
};
use uuid::Uuid;

use crate::outline::{folder_breadcrumb_path, tag_ancestor_breadcrumb_path};
use crate::perspective_ui::{PerspectiveSelection, built_in_today_accent, perspective_accent};
use crate::rail_and_archive::completed_archive_accent;
use crate::theme::{Palette, project_status_icon, project_status_label, tag_status_label};
use crate::views::BuiltInView;
use crate::widgets::paint_solid_flag;

// ---------------------------------------------------------------------------
// 1. Constants & Visual Tokens
// ---------------------------------------------------------------------------

/// Placeholder prompt rendered inside the Quick Open top search input.
pub const QUICK_OPEN_PLACEHOLDER: &str = "跳转到项目、标签、文件夹或透视… (Esc 关闭)";

/// Footer keyboard shortcut guidance shown along the bottom edge of the Quick Open card.
pub const QUICK_OPEN_FOOTER_HINT: &str = "↑↓ 选择 · Enter 跳转 · Esc 关闭";

/// Maximum number of recent active projects surfaced in the empty-query default recommendation list.
pub const DEFAULT_EMPTY_PROJECT_LIMIT: usize = 8;

/// Logical height (in px) of each selectable Quick Open result row.
pub const QUICK_OPEN_ROW_HEIGHT: f32 = 44.0;

/// Minimum logical margin kept between the Quick Open card and window edges.
pub const QUICK_OPEN_VIEWPORT_MARGIN: f32 = 12.0;

/// Maximum logical width of the centered Quick Open modal card.
pub const QUICK_OPEN_MAX_CARD_WIDTH: f32 = 580.0;

/// Maximum logical height of the scrollable results viewport inside the Quick Open card.
pub const QUICK_OPEN_MAX_LIST_HEIGHT: f32 = 360.0;

/// Slate blue-gray folder accent in Light mode.
const COLOR_FOLDER_LIGHT: Color = Color::hex(0x64748B);

/// Soft steel blue-gray folder accent in Dark mode.
const COLOR_FOLDER_DARK: Color = Color::hex(0x94A3B8);

// Relevance scoring tiers (strictly ordered to preserve the documented 4-tier priority):
//   Tier 1: Exact title / title prefix (and exact/prefix English alias)
//   Tier 2: Word-boundary prefix & ASCII acronym/initialism (`ib` -> Inbox, `td` -> Today)
//   Tier 3: Title substring > Alias substring > Breadcrumb path > Kind label
//   Tier 4: Active > OnHold > Completed > Dropped (breaks ties cleanly within tiers)
const SCORE_FULL_TITLE_EXACT_BONUS: i32 = 1_500;
const SCORE_FULL_TITLE_PREFIX_BONUS: i32 = 700;
const SCORE_TITLE_EXACT: i32 = 10_000;
const SCORE_TITLE_PREFIX: i32 = 8_500;
const SCORE_ALIAS_EXACT: i32 = 8_200;
const SCORE_ALIAS_PREFIX: i32 = 7_400;
const SCORE_TITLE_WORD_PREFIX: i32 = 6_600;
const SCORE_TITLE_MULTIWORD_ACRONYM: i32 = 6_200;
const SCORE_ALIAS_WORD_PREFIX: i32 = 6_000;
const SCORE_ALIAS_MULTIWORD_ACRONYM: i32 = 5_800;
const SCORE_TITLE_INTRAWORD_ACRONYM: i32 = 5_600;
const SCORE_ALIAS_INTRAWORD_ACRONYM: i32 = 5_400;
const SCORE_TITLE_SUBSTRING: i32 = 4_200;
const SCORE_ALIAS_SUBSTRING: i32 = 3_600;
const SCORE_BREADCRUMB_WORD_OR_PREFIX: i32 = 2_800;
const SCORE_BREADCRUMB_SUBSTRING: i32 = 2_200;
const SCORE_BREADCRUMB_ACRONYM: i32 = 1_900;
const SCORE_KIND_EXACT: i32 = 1_400;
const SCORE_KIND_MATCH: i32 = 1_000;

const BONUS_STATUS_ACTIVE: i32 = 450;
const BONUS_STATUS_ON_HOLD: i32 = 220;
const BONUS_STATUS_COMPLETED: i32 = 60;
const BONUS_STATUS_DROPPED: i32 = 0;

// ---------------------------------------------------------------------------
// 2. Navigation Target & In-Memory Index Model
// ---------------------------------------------------------------------------

/// Semantic category of a Quick Open navigation target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QuickOpenKind {
    BuiltInView,
    Perspective,
    Project,
    Folder,
    Tag,
}

impl QuickOpenKind {
    /// Concise Simplified Chinese type label displayed inside the right-hand capsule pill.
    pub const fn label(self) -> &'static str {
        match self {
            Self::BuiltInView => "视图",
            Self::Perspective => "透视",
            Self::Project => "项目",
            Self::Folder => "文件夹",
            Self::Tag => "标签",
        }
    }

    /// Lowercase English aliases searchable alongside [`Self::label`].
    pub const fn search_aliases(self) -> &'static [&'static str] {
        match self {
            Self::BuiltInView => &["view", "views", "builtin"],
            Self::Perspective => &["perspective", "perspectives"],
            Self::Project => &["project", "projects"],
            Self::Folder => &["folder", "folders"],
            Self::Tag => &["tag", "tags"],
        }
    }

    /// Deterministic display/tie-breaker ordering across target categories.
    const fn tie_order(self) -> u8 {
        match self {
            Self::BuiltInView => 0,
            Self::Perspective => 1,
            Self::Project => 2,
            Self::Folder => 3,
            Self::Tag => 4,
        }
    }
}

/// Lifecycle/activity status of an indexed Quick Open item.
///
/// Controls both optional muted/amber status badges and the Tier-4 relevance ordering
/// (`Active > OnHold > Completed > Dropped`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum QuickOpenItemStatus {
    #[default]
    Active,
    OnHold,
    Completed,
    Dropped,
}

impl QuickOpenItemStatus {
    /// Returns the relevance tie-break bonus enforcing `Active > OnHold > Completed > Dropped`.
    pub const fn rank_bonus(self) -> i32 {
        match self {
            Self::Active => BONUS_STATUS_ACTIVE,
            Self::OnHold => BONUS_STATUS_ON_HOLD,
            Self::Completed => BONUS_STATUS_COMPLETED,
            Self::Dropped => BONUS_STATUS_DROPPED,
        }
    }

    /// Returns `true` when the item is in a terminal closed state (`Completed` or `Dropped`).
    pub const fn is_closed(self) -> bool {
        matches!(self, Self::Completed | Self::Dropped)
    }

    /// Optional Simplified Chinese status pill label shown for non-active items.
    pub const fn badge_label(self) -> Option<&'static str> {
        match self {
            Self::Active => None,
            Self::OnHold => Some("搁置"),
            Self::Completed => Some("已完成"),
            Self::Dropped => Some("已放弃"),
        }
    }
}

impl From<ProjectStatus> for QuickOpenItemStatus {
    fn from(status: ProjectStatus) -> Self {
        match status {
            ProjectStatus::Active => Self::Active,
            ProjectStatus::OnHold => Self::OnHold,
            ProjectStatus::Completed => Self::Completed,
            ProjectStatus::Dropped => Self::Dropped,
        }
    }
}

impl From<TagStatus> for QuickOpenItemStatus {
    fn from(status: TagStatus) -> Self {
        match status {
            TagStatus::Active => Self::Active,
            TagStatus::OnHold => Self::OnHold,
        }
    }
}

/// Concrete navigation destination emitted when a Quick Open entry is activated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QuickOpenDestination {
    /// Switch directly to one of the 7 built-in views.
    BuiltInView(BuiltInView),
    /// Switch directly to the independent「已完成」Completed Archive stage (`OPT-16` / `F-55`).
    CompletedArchive,
    /// Switch to the Perspectives view and select either built-in「今天可做」or a custom perspective.
    Perspective(PerspectiveSelection),
    /// Switch to the Projects view and select the given project.
    Project(Uuid),
    /// Switch to the Projects view and select the given folder.
    Folder(Uuid),
    /// Switch to the Tags view and select the given tag.
    Tag(Uuid),
}

/// Single searchable navigation item indexed purely in memory for Quick Open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickOpenItem {
    /// Stable unique string identifier used for CPUI widget keys.
    pub id: String,
    /// Target category (`BuiltInView`, `Perspective`, `Project`, `Folder`, or `Tag`).
    pub kind: QuickOpenKind,
    /// Destination emitted upon activation.
    pub destination: QuickOpenDestination,
    /// Primary display title (e.g. `"收件箱"`, `"桌面端发布"`, `"办公室"`).
    pub title: String,
    /// Optional secondary breadcrumb/hierarchy path (e.g. `"工作 / Q4 冲刺"`, `"场景 / 办公室"`).
    pub breadcrumb: Option<String>,
    /// Lifecycle status used for badge rendering and `Active > OnHold > Closed` ranking.
    pub status: QuickOpenItemStatus,
    /// Optional remaining task count (views/projects/tags/perspectives) or contained project count (folders).
    pub count: Option<u64>,
    /// Whether the item carries a flag (e.g. flagged projects).
    pub flagged: bool,
    /// Additional search aliases (e.g. English names like `"inbox"`, `"forecast"`, `"today"`).
    pub aliases: Vec<String>,
    /// Optional recency timestamp (epoch milliseconds) used to surface recently modified active
    /// projects first in empty-query default mode.
    pub recency_ms: Option<i64>,
}

/// Borrowed snapshot of cached in-memory workspace models used to build the Quick Open index with
/// zero SQLite I/O.
pub struct QuickOpenIndexInput<'a> {
    pub counts: &'a WorkspaceCounts,
    pub perspective_today_count: usize,
    pub perspectives: &'a [Perspective],
    pub perspective_counts: Option<&'a HashMap<Uuid, usize>>,
    pub folders: &'a [Folder],
    pub projects: &'a [ProjectSummary],
    pub tags: &'a [TagSummary],
}

/// Returns built-in English search aliases for a [`BuiltInView`].
pub fn built_in_view_aliases(view: BuiltInView) -> Vec<String> {
    let raw: &[&str] = match view {
        BuiltInView::Inbox => &["inbox", "in box"],
        BuiltInView::Projects => &["projects", "project"],
        BuiltInView::Tags => &["tags", "tag"],
        BuiltInView::Forecast => &["forecast", "calendar", "schedule"],
        BuiltInView::Flagged => &["flagged", "flag"],
        BuiltInView::Review => &["review"],
        BuiltInView::Perspectives => &["perspectives", "perspective"],
    };
    raw.iter().map(|s| (*s).to_string()).collect()
}

/// Builds the complete in-memory Quick Open index covering built-in views, built-in and custom
/// perspectives, projects, folders, and tags with zero SQLite I/O.
pub fn build_quick_open_items(input: &QuickOpenIndexInput<'_>) -> Vec<QuickOpenItem> {
    let active_folders: Vec<&Folder> = input
        .folders
        .iter()
        .filter(|f| f.deleted_at.is_none())
        .collect();
    let active_projects: Vec<&ProjectSummary> = input
        .projects
        .iter()
        .filter(|p| p.project.deleted_at.is_none())
        .collect();
    let active_tags: Vec<&TagSummary> = input
        .tags
        .iter()
        .filter(|t| t.tag.deleted_at.is_none())
        .collect();
    let active_perspectives: Vec<&Perspective> = input
        .perspectives
        .iter()
        .filter(|p| p.deleted_at.is_none())
        .collect();

    let total_cap = BuiltInView::ALL.len()
        + 2
        + active_perspectives.len()
        + active_projects.len()
        + active_folders.len()
        + active_tags.len();
    let mut items = Vec::with_capacity(total_cap);

    // 1. Built-in views (7 items in canonical sidebar order + independent Completed Archive).
    for view in BuiltInView::ALL {
        let count = match view {
            BuiltInView::Perspectives => input.perspective_today_count as u64,
            other => other.count(input.counts),
        };
        items.push(QuickOpenItem {
            id: format!("view:{view:?}"),
            kind: QuickOpenKind::BuiltInView,
            destination: QuickOpenDestination::BuiltInView(view),
            title: view.label().to_string(),
            breadcrumb: None,
            status: QuickOpenItemStatus::Active,
            count: Some(count),
            flagged: false,
            aliases: built_in_view_aliases(view),
            recency_ms: None,
        });
    }
    items.push(QuickOpenItem {
        id: "view:CompletedArchive".to_string(),
        kind: QuickOpenKind::BuiltInView,
        destination: QuickOpenDestination::CompletedArchive,
        title: "已完成".to_string(),
        breadcrumb: Some("归档回顾".to_string()),
        status: QuickOpenItemStatus::Active,
        count: None,
        flagged: false,
        aliases: vec![
            "completed".to_string(),
            "archive".to_string(),
            "done".to_string(),
            "history".to_string(),
            "归档".to_string(),
        ],
        recency_ms: None,
    });

    // 2. Built-in「今天可做」perspective + all user-saved custom perspectives.
    items.push(QuickOpenItem {
        id: "perspective:builtin-today-doable".to_string(),
        kind: QuickOpenKind::Perspective,
        destination: QuickOpenDestination::Perspective(PerspectiveSelection::BuiltInTodayDoable),
        title: DOABLE_TODAY_TITLE.to_string(),
        breadcrumb: Some("内置透视".to_string()),
        status: QuickOpenItemStatus::Active,
        count: Some(input.perspective_today_count as u64),
        flagged: false,
        aliases: vec![
            "today".to_string(),
            "to day".to_string(),
            "today doable".to_string(),
            "doable today".to_string(),
        ],
        recency_ms: None,
    });

    for perspective in &active_perspectives {
        let matched_count = input
            .perspective_counts
            .and_then(|map| map.get(&perspective.id).copied())
            .map(|c| c as u64);
        items.push(QuickOpenItem {
            id: format!("perspective:{}", perspective.id),
            kind: QuickOpenKind::Perspective,
            destination: QuickOpenDestination::Perspective(PerspectiveSelection::Custom(
                perspective.id,
            )),
            title: perspective.title.clone(),
            breadcrumb: Some("自定义透视".to_string()),
            status: QuickOpenItemStatus::Active,
            count: matched_count,
            flagged: false,
            aliases: Vec::new(),
            recency_ms: Some(perspective.modified_at.to_datetime().timestamp_millis()),
        });
    }

    // Precompute recursive descendant project counts per folder (cycle-safe, zero SQLite I/O).
    let folder_project_counts = compute_folder_project_counts(&active_folders, &active_projects);

    // 3. Projects (with ancestor folder breadcrumb, status badge, flag, and remaining task count).
    for summary in &active_projects {
        let project = &summary.project;
        let parts = folder_breadcrumb_path(input.folders, project.folder_id);
        let breadcrumb = (!parts.is_empty()).then(|| parts.join(" / "));
        let status = QuickOpenItemStatus::from(project.status);
        let mut aliases = Vec::new();
        if project.status != ProjectStatus::Active {
            aliases.push(project_status_label(project.status).to_string());
        }
        items.push(QuickOpenItem {
            id: format!("project:{}", project.id),
            kind: QuickOpenKind::Project,
            destination: QuickOpenDestination::Project(project.id),
            title: project.title.clone(),
            breadcrumb,
            status,
            count: Some(summary.remaining_task_count),
            flagged: project.flagged,
            aliases,
            recency_ms: Some(project.modified_at.to_datetime().timestamp_millis()),
        });
    }

    // 4. Folders (with ancestor folder breadcrumb and recursive contained project count).
    for folder in &active_folders {
        let parts = folder_breadcrumb_path(input.folders, folder.parent_folder_id);
        let breadcrumb = (!parts.is_empty()).then(|| parts.join(" / "));
        let project_count = folder_project_counts.get(&folder.id).copied().unwrap_or(0) as u64;
        items.push(QuickOpenItem {
            id: format!("folder:{}", folder.id),
            kind: QuickOpenKind::Folder,
            destination: QuickOpenDestination::Folder(folder.id),
            title: folder.title.clone(),
            breadcrumb,
            status: QuickOpenItemStatus::Active,
            count: Some(project_count),
            flagged: false,
            aliases: Vec::new(),
            recency_ms: Some(folder.modified_at.to_datetime().timestamp_millis()),
        });
    }

    // 5. Tags (with parent-child hierarchy path e.g. `场景 / 办公室`, on-hold status, task count).
    for summary in &active_tags {
        let tag = &summary.tag;
        let mut hierarchy = tag_ancestor_breadcrumb_path(input.tags, tag.id);
        let breadcrumb = if hierarchy.is_empty() {
            None
        } else {
            hierarchy.push(tag.title.clone());
            Some(hierarchy.join(" / "))
        };
        let status = QuickOpenItemStatus::from(tag.status);
        let mut aliases = Vec::new();
        if tag.status == TagStatus::OnHold {
            aliases.push(tag_status_label(tag.status).to_string());
        }
        items.push(QuickOpenItem {
            id: format!("tag:{}", tag.id),
            kind: QuickOpenKind::Tag,
            destination: QuickOpenDestination::Tag(tag.id),
            title: tag.title.clone(),
            breadcrumb,
            status,
            count: Some(summary.active_task_count),
            flagged: false,
            aliases,
            recency_ms: Some(tag.modified_at.to_datetime().timestamp_millis()),
        });
    }

    items
}

fn compute_folder_project_counts(
    folders: &[&Folder],
    projects: &[&ProjectSummary],
) -> HashMap<Uuid, usize> {
    let active_ids: HashSet<Uuid> = folders.iter().map(|f| f.id).collect();
    let mut child_folders: HashMap<Option<Uuid>, Vec<Uuid>> = HashMap::new();
    for folder in folders {
        let parent = folder
            .parent_folder_id
            .filter(|pid| active_ids.contains(pid) && *pid != folder.id);
        child_folders.entry(parent).or_default().push(folder.id);
    }

    let mut direct_projects: HashMap<Uuid, usize> = HashMap::new();
    for summary in projects {
        if let Some(fid) = summary
            .project
            .folder_id
            .filter(|id| active_ids.contains(id))
        {
            *direct_projects.entry(fid).or_insert(0) += 1;
        }
    }

    let mut counts = HashMap::with_capacity(folders.len());
    for folder in folders {
        let mut visited = HashSet::new();
        let mut stack = vec![folder.id];
        let mut total = 0usize;
        while let Some(fid) = stack.pop() {
            if !visited.insert(fid) {
                continue;
            }
            total += direct_projects.get(&fid).copied().unwrap_or(0);
            if let Some(children) = child_folders.get(&Some(fid)) {
                stack.extend(children.iter().copied());
            }
        }
        counts.insert(folder.id, total);
    }
    counts
}

// ---------------------------------------------------------------------------
// 3. Smart Tokenization & Relevance Ranking Engine
// ---------------------------------------------------------------------------

/// Single ranked match returned by [`filter_and_rank_quick_open`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickOpenMatch<'a> {
    /// Borrowed reference to the matched [`QuickOpenItem`].
    pub item: &'a QuickOpenItem,
    /// Computed relevance score (higher ranks earlier; `0` in default empty-query mode).
    pub score: i32,
}

/// Filters and stably ranks `items` against `query` purely in memory (zero SQLite I/O).
///
/// - **Empty query**: surfaces built-in views, perspectives (built-in「今天可做」+ custom),
///   and up to [`DEFAULT_EMPTY_PROJECT_LIMIT`] recently active projects ready for instant launch.
/// - **Non-empty query**: splits `query` on whitespace and requires **every** token to match
///   the item's title, breadcrumb path, kind label, or English aliases (AND semantics), then
///   stably orders results by:
///   1. Exact title / title prefix (and exact/prefix English alias)
///   2. ASCII acronym / initialism (`ib` → `Inbox`, `td` → `Today`) & word-boundary prefix
///   3. Title substring strictly above ancestor breadcrumb match
///   4. `Active` > `OnHold` > `Completed` > `Dropped`
pub fn filter_and_rank_quick_open<'a>(
    items: &'a [QuickOpenItem],
    query: &str,
) -> Vec<QuickOpenMatch<'a>> {
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(|part| part.to_lowercase())
        .collect();

    if tokens.is_empty() {
        return build_default_empty_query_results(items);
    }

    let full_query_lower = tokens.join(" ");
    let mut scored: Vec<(i32, usize, &'a QuickOpenItem)> = Vec::new();

    for (orig_idx, item) in items.iter().enumerate() {
        if let Some(score) = score_item_for_tokens(item, &tokens, &full_query_lower) {
            scored.push((score, orig_idx, item));
        }
    }

    scored.sort_by(|(score_a, idx_a, item_a), (score_b, idx_b, item_b)| {
        score_b
            .cmp(score_a)
            .then_with(|| item_a.kind.tie_order().cmp(&item_b.kind.tie_order()))
            .then_with(|| {
                item_a
                    .title
                    .chars()
                    .count()
                    .cmp(&item_b.title.chars().count())
            })
            .then_with(|| idx_a.cmp(idx_b))
    });

    scored
        .into_iter()
        .map(|(score, _, item)| QuickOpenMatch { item, score })
        .collect()
}

fn build_default_empty_query_results(items: &[QuickOpenItem]) -> Vec<QuickOpenMatch<'_>> {
    let mut result = Vec::new();

    // 1. Built-in views in canonical order.
    for item in items
        .iter()
        .filter(|i| i.kind == QuickOpenKind::BuiltInView)
    {
        result.push(QuickOpenMatch { item, score: 0 });
    }

    // 2. Perspectives (built-in「今天可做」+ custom perspectives).
    for item in items
        .iter()
        .filter(|i| i.kind == QuickOpenKind::Perspective)
    {
        result.push(QuickOpenMatch { item, score: 0 });
    }

    // 3. Top recent active projects (sorted by recency_ms desc, preserving original order on ties).
    let mut active_projects: Vec<(Option<i64>, usize, &QuickOpenItem)> = items
        .iter()
        .enumerate()
        .filter(|(_, i)| {
            i.kind == QuickOpenKind::Project && i.status == QuickOpenItemStatus::Active
        })
        .map(|(idx, item)| (item.recency_ms, idx, item))
        .collect();

    active_projects.sort_by(|(rec_a, idx_a, _), (rec_b, idx_b, _)| {
        rec_b.cmp(rec_a).then_with(|| idx_a.cmp(idx_b))
    });

    for (_, _, item) in active_projects
        .into_iter()
        .take(DEFAULT_EMPTY_PROJECT_LIMIT)
    {
        result.push(QuickOpenMatch { item, score: 0 });
    }

    result
}

fn score_item_for_tokens(
    item: &QuickOpenItem,
    tokens: &[String],
    full_query_lower: &str,
) -> Option<i32> {
    let title_lower = item.title.to_lowercase();
    let breadcrumb_lower = item.breadcrumb.as_deref().map(str::to_lowercase);
    let kind_label_lower = item.kind.label().to_lowercase();
    let aliases_lower: Vec<String> = item.aliases.iter().map(|a| a.to_lowercase()).collect();

    let mut total_score: i32 = 0;

    for token in tokens {
        let token_score = score_single_token(
            token,
            &item.title,
            &title_lower,
            item.breadcrumb.as_deref(),
            breadcrumb_lower.as_deref(),
            &item.aliases,
            &aliases_lower,
            &kind_label_lower,
            item.kind.search_aliases(),
        )?;
        total_score = total_score.saturating_add(token_score);
    }

    // Whole-query bonus rewards exact or prefix full-title matches in multi-word searches.
    if tokens.len() > 1 {
        if title_lower == full_query_lower {
            total_score = total_score.saturating_add(SCORE_FULL_TITLE_EXACT_BONUS);
        } else if title_lower.starts_with(full_query_lower)
            || aliases_lower.iter().any(|a| a == full_query_lower)
        {
            total_score = total_score.saturating_add(SCORE_FULL_TITLE_PREFIX_BONUS);
        }
    }

    total_score = total_score.saturating_add(item.status.rank_bonus());
    Some(total_score)
}

#[allow(clippy::too_many_arguments)]
fn score_single_token(
    token: &str,
    title_raw: &str,
    title_lower: &str,
    breadcrumb_raw: Option<&str>,
    breadcrumb_lower: Option<&str>,
    aliases_raw: &[String],
    aliases_lower: &[String],
    kind_label_lower: &str,
    kind_aliases: &[&str],
) -> Option<i32> {
    let mut best: Option<i32> = None;
    let mut offer = |candidate: i32| {
        best = Some(best.map_or(candidate, |prev| prev.max(candidate)));
    };

    // --- 1. Title checks ---
    if title_lower == token {
        offer(SCORE_TITLE_EXACT);
    } else if title_lower.starts_with(token) {
        offer(SCORE_TITLE_PREFIX);
    } else if matches_word_boundary_prefix(title_raw, token) {
        offer(SCORE_TITLE_WORD_PREFIX);
    } else if matches_multiword_ascii_acronym(title_raw, token) {
        offer(SCORE_TITLE_MULTIWORD_ACRONYM);
    } else if matches_intraword_ascii_abbreviation(title_raw, token) {
        offer(SCORE_TITLE_INTRAWORD_ACRONYM);
    } else if title_lower.contains(token) {
        offer(SCORE_TITLE_SUBSTRING);
    }

    // --- 2. Alias checks (e.g. `inbox`, `today`, `forecast`, `ib`, `td`) ---
    for (raw_alias, lower_alias) in aliases_raw.iter().zip(aliases_lower.iter()) {
        if lower_alias == token {
            offer(SCORE_ALIAS_EXACT);
        } else if lower_alias.starts_with(token) {
            offer(SCORE_ALIAS_PREFIX);
        } else if matches_word_boundary_prefix(raw_alias, token) {
            offer(SCORE_ALIAS_WORD_PREFIX);
        } else if matches_multiword_ascii_acronym(raw_alias, token) {
            offer(SCORE_ALIAS_MULTIWORD_ACRONYM);
        } else if matches_intraword_ascii_abbreviation(raw_alias, token) {
            offer(SCORE_ALIAS_INTRAWORD_ACRONYM);
        } else if lower_alias.contains(token) {
            offer(SCORE_ALIAS_SUBSTRING);
        }
    }

    // --- 3. Ancestor breadcrumb checks ---
    if let (Some(bc_raw), Some(bc_lower)) = (breadcrumb_raw, breadcrumb_lower) {
        if bc_lower.starts_with(token) || matches_word_boundary_prefix(bc_raw, token) {
            offer(SCORE_BREADCRUMB_WORD_OR_PREFIX);
        } else if bc_lower.contains(token) {
            offer(SCORE_BREADCRUMB_SUBSTRING);
        } else if matches_multiword_ascii_acronym(bc_raw, token)
            || matches_intraword_ascii_abbreviation(bc_raw, token)
        {
            offer(SCORE_BREADCRUMB_ACRONYM);
        }
    }

    // --- 4. Kind label & kind English aliases ---
    if kind_label_lower == token || kind_aliases.contains(&token) {
        offer(SCORE_KIND_EXACT);
    } else if kind_label_lower.contains(token)
        || kind_aliases
            .iter()
            .any(|ka| ka.starts_with(token) || ka.contains(token))
    {
        offer(SCORE_KIND_MATCH);
    }

    best
}

/// Splits `text` into logical words across punctuation, whitespace, camelCase boundaries,
/// and ASCII/CJK script transitions (e.g. `"Q4冲刺"` -> `["q4", "冲刺"]`,
/// `"QuickOpen"` -> `["quick", "open"]`).
fn split_search_words(text: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut prev_char: Option<char> = None;

    for ch in text.chars() {
        let is_sep = ch.is_whitespace()
            || matches!(
                ch,
                '/' | '\\'
                    | '-'
                    | '_'
                    | '.'
                    | ':'
                    | '·'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '（'
                    | '）'
                    | ','
            );
        if is_sep {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            prev_char = None;
            continue;
        }

        let boundary = if let Some(prev) = prev_char {
            let camel = prev.is_ascii_lowercase() && ch.is_ascii_uppercase();
            let ascii_to_cjk = prev.is_ascii_alphanumeric() && !ch.is_ascii();
            let cjk_to_ascii = !prev.is_ascii() && ch.is_ascii_alphanumeric();
            camel || ascii_to_cjk || cjk_to_ascii
        } else {
            false
        };

        if boundary && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }

        for lc in ch.to_lowercase() {
            current.push(lc);
        }
        prev_char = Some(ch);
    }

    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// Returns `true` when `token` matches the prefix of any word boundary inside `text`.
fn matches_word_boundary_prefix(text: &str, token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    split_search_words(text)
        .iter()
        .any(|word| word.starts_with(token))
}

fn is_ascii_acronym_token(token: &str) -> bool {
    token.len() >= 2 && token.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Returns `true` when `token` (2+ ASCII alphanumerics) matches the leading initials of
/// consecutive words in `text` (e.g. `"qo"` → `"Quick Open"`, `"dt"` → `"Doable Today"`,
/// `"td"` → `"To Day"`).
fn matches_multiword_ascii_acronym(text: &str, token: &str) -> bool {
    if !is_ascii_acronym_token(token) {
        return false;
    }
    let words = split_search_words(text);
    if words.len() < 2 {
        return false;
    }
    let initials: String = words
        .iter()
        .filter_map(|w| w.chars().next().filter(char::is_ascii_alphanumeric))
        .collect();
    if initials.len() < token.len() {
        return false;
    }
    initials.starts_with(token) || initials.contains(token)
}

/// Returns `true` when `token` (2+ ASCII alphanumerics) matches an initial-anchored ordered
/// subsequence within a single ASCII word (e.g. `"ib"` → `"Inbox"`, `"td"` → `"Today"`,
/// `"fc"` → `"Forecast"`, `"rv"` → `"Review"`).
fn matches_intraword_ascii_abbreviation(text: &str, token: &str) -> bool {
    if !is_ascii_acronym_token(token) {
        return false;
    }
    let token_bytes = token.as_bytes();
    for word in split_search_words(text) {
        if !word.is_ascii() || word.len() < token_bytes.len() {
            continue;
        }
        let word_bytes = word.as_bytes();
        // First character must anchor at the start of the word to prevent noisy mid-word matches.
        if word_bytes[0] != token_bytes[0] {
            continue;
        }
        let mut ti = 1usize;
        for &wb in &word_bytes[1..] {
            if wb == token_bytes[ti] {
                ti += 1;
                if ti == token_bytes.len() {
                    return true;
                }
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// 4. State Machine & Action Types
// ---------------------------------------------------------------------------

/// Action emitted by [`render_quick_open_modal`] when the user navigates or closes the palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QuickOpenAction {
    /// Navigate to the selected destination (palette is already closed).
    Navigate(QuickOpenDestination),
    /// Dismiss the palette without navigating (`Escape` or dimmed backdrop click).
    Close,
}

/// Pure in-memory state machine for the `Ctrl+O` Quick Open modal command palette (`OPT-13`).
///
/// When `!is_open`, [`render_quick_open_modal`] returns `None` immediately without declaring
/// any CPUI nodes or requesting repaints.
#[derive(Debug, Clone, Default)]
pub struct QuickOpenState {
    /// Whether the Quick Open modal is currently visible.
    pub is_open: bool,
    /// Live search query text inside the top search field.
    pub query: String,
    /// Zero-based highlighted row index within the current filtered result list.
    pub selected_index: usize,
    /// One-shot flag requesting CPUI keyboard focus on the search input after opening.
    pub request_focus: bool,
    /// Most recently measured vertical scroll offset (logical px) of the results list.
    pub scroll_y: f32,

    // Internal UI bookkeeping (zero SQLite I/O).
    last_query: String,
    scroll_generation: u64,
    scroll_selected_into_view: bool,
    backdrop_pressed: bool,
    just_opened: bool,
    last_pointer_pos: Option<(f32, f32)>,
    card_rect: Rect,
    list_viewport_rect: Rect,
    row_rects: Vec<Rect>,
}

impl QuickOpenState {
    /// Creates a closed [`QuickOpenState`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens the Quick Open palette with an empty query, requesting first-frame input focus.
    pub fn open(&mut self) {
        self.is_open = true;
        self.query.clear();
        self.last_query.clear();
        self.selected_index = 0;
        self.request_focus = true;
        self.scroll_y = 0.0;
        self.scroll_generation = self.scroll_generation.wrapping_add(1);
        self.scroll_selected_into_view = false;
        self.backdrop_pressed = false;
        self.just_opened = true;
        self.last_pointer_pos = None;
        self.card_rect = Rect::default();
        self.list_viewport_rect = Rect::default();
        self.row_rects.clear();
    }

    /// Closes the Quick Open palette and clears transient overlay geometry.
    pub fn close(&mut self) {
        self.is_open = false;
        self.request_focus = false;
        self.backdrop_pressed = false;
        self.just_opened = false;
        self.scroll_selected_into_view = false;
        self.card_rect = Rect::default();
        self.list_viewport_rect = Rect::default();
        self.row_rects.clear();
    }

    /// Toggles the Quick Open palette open or closed.
    pub fn toggle(&mut self) {
        if self.is_open {
            self.close();
        } else {
            self.open();
        }
    }

    /// Updates `query` programmatically, automatically resetting `selected_index` and `scroll_y`
    /// whenever the text actually changed.
    pub fn set_query(&mut self, next_query: impl Into<String>) {
        self.query = next_query.into();
        self.sync_query_change();
    }

    /// Detects any live edit to `self.query` and resets `selected_index` to `0` and `scroll_y`
    /// to `0.0` (bumping the scroll container generation so CPUI resets scroll offset cleanly).
    pub fn sync_query_change(&mut self) -> bool {
        if self.query != self.last_query {
            self.last_query.clone_from(&self.query);
            self.selected_index = 0;
            self.scroll_y = 0.0;
            self.scroll_generation = self.scroll_generation.wrapping_add(1);
            self.scroll_selected_into_view = false;
            true
        } else {
            false
        }
    }

    /// Clamps `selected_index` cleanly into `0..len` (or `0` when `len == 0`).
    pub fn clamp_selection(&mut self, len: usize) {
        if len == 0 {
            self.selected_index = 0;
        } else if self.selected_index >= len {
            self.selected_index = len - 1;
        }
    }

    /// Advances `selected_index` downward with wrap-around and schedules scroll-into-view.
    pub fn move_selection_down(&mut self, len: usize) {
        if len == 0 {
            self.selected_index = 0;
            return;
        }
        self.selected_index = (self.selected_index + 1) % len;
        self.scroll_selected_into_view = true;
    }

    /// Moves `selected_index` upward with wrap-around and schedules scroll-into-view.
    pub fn move_selection_up(&mut self, len: usize) {
        if len == 0 {
            self.selected_index = 0;
            return;
        }
        self.selected_index = if self.selected_index == 0 {
            len - 1
        } else {
            self.selected_index - 1
        };
        self.scroll_selected_into_view = true;
    }

    /// Returns the most recently measured bounding rectangle of the centered Quick Open card.
    pub const fn card_rect(&self) -> Rect {
        self.card_rect
    }

    /// Returns the most recently measured bounding rectangle of the scrollable results viewport.
    pub const fn list_viewport_rect(&self) -> Rect {
        self.list_viewport_rect
    }

    /// Returns the most recently measured logical rectangles of rendered result rows.
    pub fn row_rects(&self) -> &[Rect] {
        &self.row_rects
    }
}

// ---------------------------------------------------------------------------
// 5. Centered Floating Modal UI Renderer
// ---------------------------------------------------------------------------

/// Layout metrics resolved for the centered Quick Open card inside `(win_w, win_h)`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct QuickOpenCardGeometry {
    x: f32,
    y: f32,
    width: f32,
    list_max_height: f32,
}

fn compute_card_geometry(win_w: f32, win_h: f32) -> QuickOpenCardGeometry {
    let margin = QUICK_OPEN_VIEWPORT_MARGIN;
    let safe_w = win_w.max(240.0);
    let safe_h = win_h.max(220.0);

    let max_card_w = (safe_w - margin * 2.0).max(200.0);
    let width = (safe_w - 48.0)
        .clamp(320.0, QUICK_OPEN_MAX_CARD_WIDTH)
        .min(max_card_w);
    let x = ((safe_w - width) * 0.5).round().max(margin);

    // Reserve vertical space for top search bar (~56px), section/padding (~22px), and footer (~34px).
    const CHROME_H: f32 = 114.0;
    let max_total_h = (safe_h - margin * 2.0).max(CHROME_H + 80.0);
    let list_max_height = (max_total_h - CHROME_H).clamp(80.0, QUICK_OPEN_MAX_LIST_HEIGHT);
    let max_card_h = list_max_height + CHROME_H;

    let preferred_y = ((safe_h - max_card_h) * 0.32).clamp(margin, 88.0);
    let max_y = (safe_h - margin - max_card_h).max(margin);
    let y = preferred_y.min(max_y).round();

    QuickOpenCardGeometry {
        x,
        y,
        width,
        list_max_height,
    }
}

/// Resolves the OmniFocus 4-inspired theme accent color for a [`QuickOpenItem`].
pub(crate) fn item_accent_color(item: &QuickOpenItem, palette: &Palette) -> Color {
    match item.destination {
        QuickOpenDestination::BuiltInView(view) => view.accent_color(palette.is_dark),
        QuickOpenDestination::CompletedArchive => completed_archive_accent(palette.is_dark),
        QuickOpenDestination::Perspective(PerspectiveSelection::BuiltInTodayDoable) => {
            built_in_today_accent(palette.is_dark)
        }
        QuickOpenDestination::Perspective(PerspectiveSelection::Custom(_)) => {
            perspective_accent(palette.is_dark)
        }
        QuickOpenDestination::Project(_) => match item.status {
            QuickOpenItemStatus::Active => BuiltInView::Projects.accent_color(palette.is_dark),
            QuickOpenItemStatus::OnHold => palette.status_on_hold,
            QuickOpenItemStatus::Completed => palette.status_completed,
            QuickOpenItemStatus::Dropped => palette.status_dropped,
        },
        QuickOpenDestination::Folder(_) => {
            if palette.is_dark {
                COLOR_FOLDER_DARK
            } else {
                COLOR_FOLDER_LIGHT
            }
        }
        QuickOpenDestination::Tag(_) => match item.status {
            QuickOpenItemStatus::Active => BuiltInView::Tags.accent_color(palette.is_dark),
            QuickOpenItemStatus::OnHold => palette.status_on_hold,
            QuickOpenItemStatus::Completed => palette.status_completed,
            QuickOpenItemStatus::Dropped => palette.status_dropped,
        },
    }
}

/// Resolves the CPUI stroke icon representing a [`QuickOpenItem`].
const fn item_icon(item: &QuickOpenItem) -> IconName {
    match item.destination {
        QuickOpenDestination::BuiltInView(view) => view.icon(),
        QuickOpenDestination::CompletedArchive => IconName::SquareCheck,
        QuickOpenDestination::Perspective(_) => IconName::Layers,
        QuickOpenDestination::Project(_) => match item.status {
            QuickOpenItemStatus::Active => project_status_icon(fovea_core::ProjectStatus::Active),
            QuickOpenItemStatus::OnHold => project_status_icon(fovea_core::ProjectStatus::OnHold),
            QuickOpenItemStatus::Completed => {
                project_status_icon(fovea_core::ProjectStatus::Completed)
            }
            QuickOpenItemStatus::Dropped => project_status_icon(fovea_core::ProjectStatus::Dropped),
        },
        QuickOpenDestination::Folder(_) => IconName::Folder,
        QuickOpenDestination::Tag(_) => IconName::Tag,
    }
}

/// Renders the centered Quick Open floating command palette modal, deriving Fovea's [`Palette`]
/// automatically from the active CPUI [`cpui::Theme`].
///
/// Returns:
/// - `None` immediately when `!state.is_open` (zero nodes declared, zero repaints);
/// - `Some(QuickOpenAction::Navigate(dest))` when the user activates an entry via `Enter` or click;
/// - `Some(QuickOpenAction::Close)` when dismissed via `Escape` or clicking the dimmed backdrop.
pub fn render_quick_open_modal(
    ui: &mut Ui<'_>,
    state: &mut QuickOpenState,
    items: &[QuickOpenItem],
) -> Option<QuickOpenAction> {
    if !state.is_open {
        return None;
    }
    let palette = Palette::from_theme(&ui.theme());
    render_quick_open_modal_with_palette(ui, &palette, state, items)
}

/// Crate-internal variant reusing an already-resolved [`Palette`] from `FoveaApp`.
pub(crate) fn render_quick_open_modal_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut QuickOpenState,
    items: &[QuickOpenItem],
) -> Option<QuickOpenAction> {
    if !state.is_open {
        return None;
    }

    let (win_w, win_h) = ui.window_size();
    let geom = compute_card_geometry(win_w, win_h);
    let scrim = if palette.is_dark {
        Color::hex(0x000000).alpha(0.54)
    } else {
        Color::hex(0x0F172A).alpha(0.26)
    };
    let shadow_color = Color::hex(0x000000).alpha(if palette.is_dark { 0.58 } else { 0.22 });

    let input_pointer = ui.input().pointer;
    let input_pressed = ui.input().pressed;
    let input_released = ui.input().released;
    let input_down = ui.input().down;
    let input_keys: Vec<Key> = ui.input().keys.clone();
    let just_opened = state.just_opened;

    let pointer_moved = input_pointer != state.last_pointer_pos;
    if input_pointer.is_some() {
        state.last_pointer_pos = input_pointer;
    }

    let mut emitted_action: Option<QuickOpenAction> = None;
    let mut hovered_row_idx: Option<usize> = None;
    let mut clicked_destination: Option<QuickOpenDestination> = None;
    let mut measured_scroll_y = state.scroll_y;
    let mut measured_list_vp = state.list_viewport_rect;
    let mut measured_row_rects: Vec<Rect> = Vec::new();
    let prev_list_vp = state.list_viewport_rect;

    // Layer 1: Full-window dimmed scrim intercepts clicks outside the card.
    ui.key("fovea-quick-open-scrim", |ui| {
        let _ = ui
            .overlay(Place::Fill)
            .bg(scrim)
            .children_with_response(|_| {});
    });

    // Layer 2: Centered floating Quick Open card.
    let card_resp = ui.key("fovea-quick-open-card", |ui| {
        let (_, resp) = ui
            .overlay(Place::At(geom.x, geom.y))
            .w(geom.width)
            .bg(palette.inspector_card_bg)
            .border(1, palette.inspector_border)
            .rounded(12)
            .shadow(28, 10, shadow_color)
            .children_with_response(|ui| {
                // --- Top Search Bar ---
                let input_resp = ui
                    .row()
                    .w_fill()
                    .px(14)
                    .py(12)
                    .items_center()
                    .children(|ui| {
                        ui.text_input(&mut state.query)
                            .icon(IconName::Search)
                            .placeholder(QUICK_OPEN_PLACEHOLDER)
                            .clearable()
                            .aria_label("快速跳转搜索")
                            .w_fill()
                            .response()
                    });

                if std::mem::take(&mut state.request_focus) {
                    ui.focus(&input_resp);
                }

                // Reset selection and scroll whenever the query string changed.
                state.sync_query_change();

                // Compute filtered & ranked results from the current query (zero SQLite I/O).
                let matches = filter_and_rank_quick_open(items, &state.query);
                state.clamp_selection(matches.len());

                // Handle Escape / ArrowDown / ArrowUp / Enter deterministically.
                let escape_pressed = input_keys.contains(&Key::Escape)
                    || ui.key_pressed_on(&input_resp, Key::Escape)
                    || ui.key_pressed(Key::Escape);
                if escape_pressed {
                    emitted_action = Some(QuickOpenAction::Close);
                } else {
                    for &key in &input_keys {
                        match key {
                            Key::Down => state.move_selection_down(matches.len()),
                            Key::Up => state.move_selection_up(matches.len()),
                            _ => {}
                        }
                    }

                    let enter_pressed = input_resp.submitted() || input_keys.contains(&Key::Enter);
                    if enter_pressed && let Some(selected) = matches.get(state.selected_index) {
                        emitted_action = Some(QuickOpenAction::Navigate(selected.item.destination));
                    }
                }

                // Hairline separator below search input.
                ui.row()
                    .w_fill()
                    .h(1)
                    .bg(palette.inspector_divider)
                    .children(|_| {});

                // --- Results Scroll Viewport ---
                let scroll_gen = state.scroll_generation;
                let scroll_into_view = std::mem::take(&mut state.scroll_selected_into_view);
                let selected_index = state.selected_index;
                let is_empty_query = state.query.trim().is_empty();
                let header_label = if is_empty_query {
                    format!("常用快捷入口 · {} 项", matches.len())
                } else {
                    format!("匹配结果 · {} 项", matches.len())
                };

                let (anchor_rect, list_vp_resp) =
                    ui.key(("fovea-quick-open-scroll", scroll_gen), |ui| {
                        ui.column()
                            .w_fill()
                            .max_h(geom.list_max_height)
                            .children_with_response(|ui| {
                                ui.scroll()
                                    .w_fill()
                                    .max_h(geom.list_max_height)
                                    .px(8)
                                    .py(6)
                                    .children(|ui| {
                                        let (_, anchor_resp) = ui
                                            .column()
                                            .w_fill()
                                            .h(0)
                                            .children_with_response(|_| {});

                                        if matches.is_empty() {
                                            ui.column()
                                                .w_fill()
                                                .py(28)
                                                .px(16)
                                                .gap(6)
                                                .items_center()
                                                .children(|ui| {
                                                    ui.icon(IconName::Search)
                                                        .size(20)
                                                        .text_color(palette.text_muted);
                                                    ui.text("未找到匹配的导航目标")
                                                        .text_size(13)
                                                        .font_medium()
                                                        .text_color(palette.text_secondary);
                                                    ui.text(
                                                        "试试输入视图名（收件箱 / inbox）、项目、文件夹、标签或透视关键词",
                                                    )
                                                    .text_size(11)
                                                    .text_color(palette.text_muted);
                                                });
                                        } else {
                                            ui.row()
                                                .w_fill()
                                                .px(10)
                                                .pt(2)
                                                .pb(4)
                                                .items_center()
                                                .children(|ui| {
                                                    ui.text(&header_label)
                                                        .text_size(11)
                                                        .font_medium()
                                                        .text_color(palette.text_muted);
                                                });

                                            measured_row_rects =
                                                vec![Rect::default(); matches.len()];
                                            for (idx, matched) in matches.iter().enumerate() {
                                                let is_selected = idx == selected_index;
                                                let row_resp = ui.key(
                                                    ("quick-open-row", &matched.item.id),
                                                    |ui| {
                                                        render_quick_open_row(
                                                            ui,
                                                            palette,
                                                            matched.item,
                                                            is_selected,
                                                        )
                                                    },
                                                );
                                                measured_row_rects[idx] = row_resp.rect();

                                                if is_selected && scroll_into_view {
                                                    ui.scroll_into_view(&row_resp);
                                                }
                                                if row_resp.hovered() {
                                                    ui.set_cursor(CursorIcon::Pointer);
                                                    if pointer_moved {
                                                        hovered_row_idx = Some(idx);
                                                    }
                                                }
                                                if row_resp.clicked() {
                                                    clicked_destination =
                                                        Some(matched.item.destination);
                                                }
                                            }
                                        }

                                        anchor_resp.rect()
                                    })
                            })
                    });

                measured_list_vp = list_vp_resp.rect();
                let vp_top = if prev_list_vp.h > 1.0 {
                    prev_list_vp.y
                } else {
                    measured_list_vp.y
                } + 6.0;
                if anchor_rect.w > 0.0 {
                    measured_scroll_y = (vp_top - anchor_rect.y).max(0.0);
                }

                // Hairline separator above footer.
                ui.row()
                    .w_fill()
                    .h(1)
                    .bg(palette.inspector_divider)
                    .children(|_| {});

                // --- Compact Keyboard Hint Footer ---
                let footer_counter = if matches.is_empty() {
                    "0 项".to_string()
                } else {
                    format!("{} / {} 项", selected_index + 1, matches.len())
                };
                ui.row()
                    .w_fill()
                    .px(14)
                    .py(8)
                    .bg(palette.outline_header_bg)
                    .items_center()
                    .children(|ui| {
                        ui.text(QUICK_OPEN_FOOTER_HINT)
                            .text_size(11)
                            .text_color(palette.text_muted);
                        ui.spacer();
                        ui.text(&footer_counter)
                            .text_size(11)
                            .text_color(palette.text_muted);
                    });
            });
        resp
    });

    // Record measured layout geometry for hit-testing and viewport invariants.
    if card_resp.rect().w > 0.0 && card_resp.rect().h > 0.0 {
        state.card_rect = card_resp.rect();
    } else {
        state.card_rect = Rect::new(geom.x, geom.y, geom.width, geom.list_max_height + 114.0);
    }
    state.list_viewport_rect = measured_list_vp;
    state.scroll_y = measured_scroll_y;
    state.row_rects = measured_row_rects;
    state.just_opened = false;

    // Mouse hover syncs highlight smoothly without fighting keyboard navigation.
    if let Some(hover_idx) = hovered_row_idx {
        state.selected_index = hover_idx;
    }

    // Priority 1: Row click immediately navigates and closes.
    if let Some(dest) = clicked_destination {
        state.close();
        return Some(QuickOpenAction::Navigate(dest));
    }

    // Priority 2: Keyboard Escape or Enter action.
    if let Some(action) = emitted_action {
        state.close();
        return Some(action);
    }

    // Priority 3: Clicking on the dimmed backdrop outside the centered card closes cleanly.
    if !just_opened && state.card_rect.w > 0.0 {
        let outside_card = input_pointer.is_some_and(|(px, py)| !state.card_rect.contains(px, py));
        if input_pressed && outside_card {
            state.backdrop_pressed = !input_released;
            state.close();
            return Some(QuickOpenAction::Close);
        } else if input_released && state.backdrop_pressed {
            state.backdrop_pressed = false;
            if outside_card {
                state.close();
                return Some(QuickOpenAction::Close);
            }
        } else if !input_down {
            state.backdrop_pressed = false;
        }
    }

    None
}

/// Renders a single OmniFocus 4-styled Quick Open result row on a fill-width CPUI `Canvas`.
///
/// All elements are laid out strictly inside `p.size()` with UTF-8 safe ellipsis truncation so
/// long CJK/ASCII titles and breadcrumbs never collide with right-hand capsules or overflow at
/// 150%+ DPI.
fn render_quick_open_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    item: &QuickOpenItem,
    selected: bool,
) -> Response {
    let accent = item_accent_color(item, palette);
    let icon = item_icon(item);
    let kind_label = item.kind.label();
    let status_badge = item.status.badge_label();
    let status_color = match item.status {
        QuickOpenItemStatus::Active => palette.status_active,
        QuickOpenItemStatus::OnHold => palette.status_on_hold,
        QuickOpenItemStatus::Completed => palette.status_completed,
        QuickOpenItemStatus::Dropped => palette.status_dropped,
    };
    let is_closed = item.status.is_closed();
    let count_text = item.count.filter(|&c| c > 0).map(|c| {
        if c > 99 {
            "99+".to_string()
        } else {
            c.to_string()
        }
    });
    let flagged = item.flagged;
    let title = item.title.clone();
    let breadcrumb = item.breadcrumb.clone();
    let palette = *palette;

    let aria_label = match &breadcrumb {
        Some(bc) => format!("{}（{} · {}）", title, kind_label, bc),
        None => format!("{}（{}）", title, kind_label),
    };

    let mut canvas = ui
        .canvas(Sizing::FILL, QUICK_OPEN_ROW_HEIGHT)
        .rounded(8)
        .aria_role(Role::ListItem)
        .aria_label(&aria_label);
    if selected {
        canvas = canvas.aria_value("已选中");
    }

    canvas.paint(move |p| {
        let (w, h) = p.size();
        if w <= 0.0 || h <= 0.0 {
            return;
        }

        let hovered = p.response().hovered();
        if selected {
            p.rounded(Rect::new(0.0, 0.0, w, h), 8.0, palette.outline_selected_bg);
            // Crisp OmniFocus-style left accent indicator bar on the selected row.
            p.rounded(Rect::new(2.0, 8.0, 3.0, (h - 16.0).max(4.0)), 1.5, accent);
        } else if hovered {
            p.rounded(Rect::new(0.0, 0.0, w, h), 8.0, palette.row_hover);
        }

        // Left theme-colored icon micro-badge + subtle status dot.
        let badge_size = 26.0;
        let badge_x = 10.0;
        let badge_y = ((h - badge_size) * 0.5).round();
        let badge_bg = accent.alpha(if palette.is_dark { 0.22 } else { 0.13 });
        p.rounded(
            Rect::new(badge_x, badge_y, badge_size, badge_size),
            badge_size * 0.5,
            badge_bg,
        );
        let icon_size = 14.0;
        p.icon(
            icon,
            Rect::new(
                badge_x + (badge_size - icon_size) * 0.5,
                badge_y + (badge_size - icon_size) * 0.5,
                icon_size,
                icon_size,
            ),
            accent,
        );

        // Right-hand badges laid out strictly right-to-left from `w - 10.0`.
        let text_x = badge_x + badge_size + 10.0;
        let mut right_edge = (w - 10.0).max(text_x);

        // 1. Numeric count bubble (remaining tasks / contained projects).
        if let Some(ref ctext) = count_text {
            let count_font = Font::ui(11.0).weight(FontWeight::MEDIUM);
            let num_w = p.measure(count_font, ctext);
            let pill_h = 18.0;
            let pill_w = (num_w + 11.0).max(22.0);
            if right_edge - pill_w >= text_x + 48.0 {
                let pill_x = right_edge - pill_w;
                let pill_y = ((h - pill_h) * 0.5).round();
                let pill_bg = if selected {
                    accent.alpha(if palette.is_dark { 0.28 } else { 0.18 })
                } else {
                    palette.outline_badge_bg
                };
                let pill_fg = if selected {
                    accent
                } else {
                    palette.text_secondary
                };
                p.rounded(
                    Rect::new(pill_x, pill_y, pill_w, pill_h),
                    pill_h * 0.5,
                    pill_bg,
                );
                p.text(
                    count_font,
                    (pill_x + (pill_w - num_w) * 0.5, pill_y + 2.5),
                    ctext,
                    pill_fg,
                );
                right_edge = pill_x - 6.0;
            }
        }

        // 2. Kind capsule pill (`视图` / `透视` / `项目` / `文件夹` / `标签`).
        {
            let kind_font = Font::ui(10.5).weight(FontWeight::MEDIUM);
            let kw = p.measure(kind_font, kind_label);
            let pill_h = 19.0;
            let pill_w = kw + 13.0;
            if right_edge - pill_w >= text_x + 40.0 {
                let pill_x = right_edge - pill_w;
                let pill_y = ((h - pill_h) * 0.5).round();
                let pill_bg = accent.alpha(if palette.is_dark { 0.18 } else { 0.11 });
                p.rounded(
                    Rect::new(pill_x, pill_y, pill_w, pill_h),
                    pill_h * 0.5,
                    pill_bg,
                );
                p.text(
                    kind_font,
                    (pill_x + (pill_w - kw) * 0.5, pill_y + 3.0),
                    kind_label,
                    accent,
                );
                right_edge = pill_x - 6.0;
            }
        }

        // 3. Optional non-active status micro-capsule (`搁置` / `已完成` / `已放弃`).
        if let Some(slabel) = status_badge {
            let st_font = Font::ui(10.5).weight(FontWeight::MEDIUM);
            let sw = p.measure(st_font, slabel);
            let pill_h = 18.0;
            let pill_w = sw + 11.0;
            if right_edge - pill_w >= text_x + 40.0 {
                let pill_x = right_edge - pill_w;
                let pill_y = ((h - pill_h) * 0.5).round();
                let pill_bg = status_color.alpha(if palette.is_dark { 0.20 } else { 0.12 });
                p.rounded(
                    Rect::new(pill_x, pill_y, pill_w, pill_h),
                    pill_h * 0.5,
                    pill_bg,
                );
                p.text(
                    st_font,
                    (pill_x + (pill_w - sw) * 0.5, pill_y + 2.5),
                    slabel,
                    status_color,
                );
                right_edge = pill_x - 6.0;
            }
        }

        // 4. Optional project flag indicator.
        if flagged && right_edge - 14.0 >= text_x + 40.0 {
            let fx = right_edge - 14.0;
            let fy = ((h - 14.0) * 0.5).round();
            paint_solid_flag(p, Rect::new(fx, fy, 14.0, 14.0), palette.flag_active);
            right_edge = fx - 6.0;
        }

        // Middle text column: primary title + optional muted breadcrumb path.
        let avail_w = (right_edge - text_x - 4.0).max(0.0);
        let title_font = if selected {
            Font::ui(13.0).weight(FontWeight::SEMIBOLD)
        } else {
            Font::ui(13.0).weight(FontWeight::MEDIUM)
        };
        let title_color = if is_closed {
            palette.text_muted
        } else {
            palette.text_primary
        };
        let fitted_title = fit_text_to_width(p, title_font, &title, avail_w);

        if let Some(ref bc) = breadcrumb {
            p.text(title_font, (text_x, 6.0), &fitted_title, title_color);
            let sub_font = Font::ui(11.0);
            let fitted_sub = fit_text_to_width(p, sub_font, bc, avail_w);
            p.text(sub_font, (text_x, 24.5), &fitted_sub, palette.text_muted);
        } else {
            p.text(
                title_font,
                (text_x, ((h - 16.0) * 0.5).round()),
                &fitted_title,
                title_color,
            );
        }
    })
}

/// Truncates `text` cleanly at UTF-8 char boundaries with `"…"` so it never exceeds `max_width`.
fn fit_text_to_width(p: &cpui::Painter<'_>, font: Font, text: &str, max_width: f32) -> String {
    if max_width <= 0.0 || text.is_empty() {
        return String::new();
    }
    if p.measure(font, text) <= max_width {
        return text.to_string();
    }
    const ELLIPSIS: &str = "…";
    let ellipsis_w = p.measure(font, ELLIPSIS);
    if ellipsis_w > max_width {
        return String::new();
    }

    let char_indices: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    let mut lo = 0usize;
    let mut hi = char_indices.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let end_byte = char_indices.get(mid).copied().unwrap_or(text.len());
        let candidate = format!("{}{ELLIPSIS}", &text[..end_byte]);
        if p.measure(font, &candidate) <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let end_byte = char_indices.get(lo).copied().unwrap_or(text.len());
    format!("{}{ELLIPSIS}", &text[..end_byte])
}

// ---------------------------------------------------------------------------
// 6. Comprehensive Unit & CPUI Offscreen Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    use chrono::{TimeZone, Utc};
    use cpui::{App, Context, Key, Offscreen, Rect, Style, Theme, Ui};
    use fovea_core::{
        DOABLE_TODAY_TITLE, Folder, Perspective, Project, ProjectStatus, ProjectSummary,
        ProjectType, SortOrder, Tag, TagStatus, TagSummary, UtcTimestamp, WorkspaceCounts,
    };
    use uuid::Uuid;

    use super::{
        DEFAULT_EMPTY_PROJECT_LIMIT, QUICK_OPEN_VIEWPORT_MARGIN, QuickOpenAction,
        QuickOpenDestination, QuickOpenIndexInput, QuickOpenItem, QuickOpenItemStatus,
        QuickOpenKind, QuickOpenState, build_quick_open_items, filter_and_rank_quick_open,
        render_quick_open_modal,
    };
    use crate::perspective_ui::PerspectiveSelection;
    use crate::views::BuiltInView;

    fn ts(year: i32, month: u32, day: u32, hour: u32) -> UtcTimestamp {
        UtcTimestamp::from_datetime(Utc.with_ymd_and_hms(year, month, day, hour, 0, 0).unwrap())
            .unwrap()
    }

    fn sample_counts() -> WorkspaceCounts {
        WorkspaceCounts {
            inbox_tasks: 5,
            active_projects: 4,
            active_tags: 3,
            flagged_tasks: 2,
            forecast_due_tasks: 6,
            due_review_projects: 1,
            schema_version: 1,
        }
    }

    fn make_folder(id: Uuid, title: &str, parent_folder_id: Option<Uuid>) -> Folder {
        Folder {
            id,
            title: title.to_string(),
            parent_folder_id,
            sort_key: "a0".to_string(),
            created_at: ts(2026, 12, 1, 9),
            modified_at: ts(2026, 12, 2, 9),
            deleted_at: None,
        }
    }

    fn make_project(
        id: Uuid,
        title: &str,
        folder_id: Option<Uuid>,
        status: ProjectStatus,
        remaining_task_count: u64,
        modified_day: u32,
    ) -> ProjectSummary {
        ProjectSummary {
            project: Project {
                id,
                title: title.to_string(),
                note: None,
                folder_id,
                sort_key: "a0".to_string(),
                project_type: ProjectType::Parallel,
                status,
                defer_at: None,
                planned_at: None,
                due_at: None,
                flagged: false,
                auto_complete: false,
                review_interval_days: None,
                last_reviewed_at: None,
                next_review_at: None,
                completed_at: (status == ProjectStatus::Completed)
                    .then(|| ts(2026, 12, modified_day, 10)),
                dropped_at: (status == ProjectStatus::Dropped)
                    .then(|| ts(2026, 12, modified_day, 10)),
                created_at: ts(2026, 12, 1, 9),
                modified_at: ts(2026, 12, modified_day, 12),
                deleted_at: None,
            },
            remaining_task_count,
            due_soon_days: 2,
        }
    }

    fn make_tag(
        id: Uuid,
        title: &str,
        parent_tag_id: Option<Uuid>,
        status: TagStatus,
        active_task_count: u64,
    ) -> TagSummary {
        TagSummary {
            tag: Tag {
                id,
                title: title.to_string(),
                sort_key: "a0".to_string(),
                parent_tag_id,
                status,
                children_mutually_exclusive: false,
                created_at: ts(2026, 12, 1, 9),
                modified_at: ts(2026, 12, 2, 9),
                deleted_at: None,
            },
            active_task_count,
        }
    }

    fn make_perspective(id: Uuid, title: &str) -> Perspective {
        Perspective {
            id,
            title: title.to_string(),
            icon: None,
            sort_key: "a0".to_string(),
            filter_rules_json: "{}".to_string(),
            group_by: None,
            sort_by: None,
            sort_order: SortOrder::Asc,
            created_at: ts(2026, 12, 1, 9),
            modified_at: ts(2026, 12, 2, 9),
            deleted_at: None,
        }
    }

    fn sample_workspace_items() -> (Vec<QuickOpenItem>, Uuid, Uuid, Uuid, Uuid, Uuid, Uuid, Uuid) {
        let counts = sample_counts();
        let f_work = Uuid::new_v4();
        let f_q4 = Uuid::new_v4();
        let p_release = Uuid::new_v4();
        let p_hold = Uuid::new_v4();
        let t_ctx = Uuid::new_v4();
        let t_office = Uuid::new_v4();
        let persp_fast = Uuid::new_v4();

        let folders = vec![
            make_folder(f_work, "工作", None),
            make_folder(f_q4, "Q4 冲刺", Some(f_work)),
        ];
        let projects = vec![
            make_project(
                p_release,
                "桌面端发布",
                Some(f_q4),
                ProjectStatus::Active,
                7,
                8,
            ),
            make_project(
                p_hold,
                "年度归档",
                Some(f_work),
                ProjectStatus::OnHold,
                3,
                4,
            ),
        ];
        let tags = vec![
            make_tag(t_ctx, "场景", None, TagStatus::Active, 4),
            make_tag(t_office, "办公室", Some(t_ctx), TagStatus::OnHold, 2),
        ];
        let perspectives = vec![make_perspective(persp_fast, "快速行动 ≤15m")];
        let mut p_counts = HashMap::new();
        p_counts.insert(persp_fast, 9);

        let items = build_quick_open_items(&QuickOpenIndexInput {
            counts: &counts,
            perspective_today_count: 11,
            perspectives: &perspectives,
            perspective_counts: Some(&p_counts),
            folders: &folders,
            projects: &projects,
            tags: &tags,
        });

        (
            items, f_work, f_q4, p_release, p_hold, t_ctx, t_office, persp_fast,
        )
    }

    struct QuickOpenHarnessApp {
        state: QuickOpenState,
        items: Vec<QuickOpenItem>,
        actions: Vec<QuickOpenAction>,
        under_btn_rect: Rect,
        under_btn_clicks: usize,
    }

    impl QuickOpenHarnessApp {
        fn new(items: Vec<QuickOpenItem>) -> Self {
            Self {
                state: QuickOpenState::new(),
                items,
                actions: Vec::new(),
                under_btn_rect: Rect::default(),
                under_btn_clicks: 0,
            }
        }
    }

    impl App for QuickOpenHarnessApp {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            ui.column().fill().p(16).gap(12).children(|ui| {
                ui.text("主舞台底层内容").text_size(14);
                let btn = ui.button("底层测试按钮").response();
                self.under_btn_rect = btn.rect();
                if btn.clicked() {
                    self.under_btn_clicks += 1;
                }
                ui.container(Style::default().h(160));
            });

            if let Some(action) = render_quick_open_modal(ui, &mut self.state, &self.items) {
                self.actions.push(action);
            }
        }
    }

    fn rect_center(r: Rect) -> (f32, f32) {
        (r.x + r.w * 0.5, r.y + r.h * 0.5)
    }

    // -----------------------------------------------------------------------
    // Unit Tests (Index Model, Ranking Engine, State Machine)
    // -----------------------------------------------------------------------

    #[test]
    fn build_index_covers_all_five_categories_with_breadcrumbs_counts_and_skips_deleted() {
        let counts = sample_counts();
        let f_work = Uuid::new_v4();
        let f_q4 = Uuid::new_v4();
        let mut f_deleted = make_folder(Uuid::new_v4(), "已删文件夹", None);
        f_deleted.deleted_at = Some(ts(2026, 12, 3, 10));

        let p_release = Uuid::new_v4();
        let mut p_deleted = make_project(
            Uuid::new_v4(),
            "已删项目",
            Some(f_work),
            ProjectStatus::Active,
            5,
            5,
        );
        p_deleted.project.deleted_at = Some(ts(2026, 12, 3, 10));

        let t_ctx = Uuid::new_v4();
        let t_office = Uuid::new_v4();
        let persp_id = Uuid::new_v4();

        let folders = vec![
            make_folder(f_work, "工作", None),
            make_folder(f_q4, "Q4 冲刺", Some(f_work)),
            f_deleted,
        ];
        let projects = vec![
            make_project(
                p_release,
                "桌面端发布",
                Some(f_q4),
                ProjectStatus::Active,
                7,
                8,
            ),
            p_deleted,
        ];
        let tags = vec![
            make_tag(t_ctx, "场景", None, TagStatus::Active, 4),
            make_tag(t_office, "办公室", Some(t_ctx), TagStatus::OnHold, 2),
        ];
        let perspectives = vec![make_perspective(persp_id, "高优旗标")];
        let mut persp_counts = HashMap::new();
        persp_counts.insert(persp_id, 6);

        let items = build_quick_open_items(&QuickOpenIndexInput {
            counts: &counts,
            perspective_today_count: 11,
            perspectives: &perspectives,
            perspective_counts: Some(&persp_counts),
            folders: &folders,
            projects: &projects,
            tags: &tags,
        });

        // 7 built-in views + Completed Archive + 2 perspectives + 1 active project + 2 active folders + 2 active tags = 15
        assert_eq!(items.len(), 15);
        assert!(items.iter().all(|i| !i.title.contains("已删")));

        let inbox = items
            .iter()
            .find(|i| i.destination == QuickOpenDestination::BuiltInView(BuiltInView::Inbox))
            .unwrap();
        assert_eq!(inbox.title, "收件箱");
        assert_eq!(inbox.count, Some(5));
        assert!(inbox.aliases.iter().any(|a| a == "inbox"));

        let today = items
            .iter()
            .find(|i| {
                i.destination
                    == QuickOpenDestination::Perspective(PerspectiveSelection::BuiltInTodayDoable)
            })
            .unwrap();
        assert_eq!(today.title, DOABLE_TODAY_TITLE);
        assert_eq!(today.count, Some(11));

        let custom_p = items
            .iter()
            .find(|i| {
                i.destination
                    == QuickOpenDestination::Perspective(PerspectiveSelection::Custom(persp_id))
            })
            .unwrap();
        assert_eq!(custom_p.count, Some(6));

        let proj = items
            .iter()
            .find(|i| i.destination == QuickOpenDestination::Project(p_release))
            .unwrap();
        assert_eq!(proj.breadcrumb.as_deref(), Some("工作 / Q4 冲刺"));
        assert_eq!(proj.count, Some(7));
        assert_eq!(proj.status, QuickOpenItemStatus::Active);

        let work_folder = items
            .iter()
            .find(|i| i.destination == QuickOpenDestination::Folder(f_work))
            .unwrap();
        assert_eq!(work_folder.breadcrumb, None);
        assert_eq!(
            work_folder.count,
            Some(1),
            "folder must count recursive descendant non-deleted projects"
        );

        let q4_folder = items
            .iter()
            .find(|i| i.destination == QuickOpenDestination::Folder(f_q4))
            .unwrap();
        assert_eq!(q4_folder.breadcrumb.as_deref(), Some("工作"));
        assert_eq!(q4_folder.count, Some(1));

        let office_tag = items
            .iter()
            .find(|i| i.destination == QuickOpenDestination::Tag(t_office))
            .unwrap();
        assert_eq!(office_tag.breadcrumb.as_deref(), Some("场景 / 办公室"));
        assert_eq!(office_tag.status, QuickOpenItemStatus::OnHold);
        assert_eq!(office_tag.count, Some(2));
    }

    #[test]
    fn empty_query_returns_default_views_perspectives_and_capped_recent_active_projects() {
        let counts = sample_counts();
        let mut projects = Vec::new();
        for day in 1..=12u32 {
            projects.push(make_project(
                Uuid::new_v4(),
                &format!("活跃项目-{day:02}"),
                None,
                ProjectStatus::Active,
                u64::from(day),
                day,
            ));
        }
        projects.push(make_project(
            Uuid::new_v4(),
            "搁置项目",
            None,
            ProjectStatus::OnHold,
            2,
            20,
        ));
        projects.push(make_project(
            Uuid::new_v4(),
            "已完成项目",
            None,
            ProjectStatus::Completed,
            0,
            25,
        ));

        let custom_persp = make_perspective(Uuid::new_v4(), "今日聚焦");
        let items = build_quick_open_items(&QuickOpenIndexInput {
            counts: &counts,
            perspective_today_count: 3,
            perspectives: &[custom_persp],
            perspective_counts: None,
            folders: &[],
            projects: &projects,
            tags: &[],
        });

        let empty_matches = filter_and_rank_quick_open(&items, "   ");
        // 8 views (7 built-in + Completed Archive) + 2 perspectives + DEFAULT_EMPTY_PROJECT_LIMIT (8) recent active projects
        assert_eq!(empty_matches.len(), 8 + 2 + DEFAULT_EMPTY_PROJECT_LIMIT);

        assert_eq!(empty_matches[0].item.kind, QuickOpenKind::BuiltInView);
        assert_eq!(
            empty_matches[7].item.destination,
            QuickOpenDestination::CompletedArchive
        );
        assert_eq!(empty_matches[8].item.kind, QuickOpenKind::Perspective);
        assert_eq!(empty_matches[9].item.kind, QuickOpenKind::Perspective);

        let default_projects: Vec<&str> = empty_matches[10..]
            .iter()
            .map(|m| m.item.title.as_str())
            .collect();
        assert_eq!(default_projects.len(), DEFAULT_EMPTY_PROJECT_LIMIT);
        assert_eq!(
            default_projects[0], "活跃项目-12",
            "most recently modified active project should appear first"
        );
        assert_eq!(default_projects[7], "活跃项目-05");
        assert!(
            empty_matches
                .iter()
                .all(|m| m.item.status == QuickOpenItemStatus::Active),
            "empty-query defaults must exclude on-hold and completed projects"
        );
    }

    #[test]
    fn multi_token_chinese_and_search_matches_title_and_breadcrumbs_with_title_priority() {
        let (mut items, _, f_q4, p_release, _, _, t_office, _) = sample_workspace_items();
        // Add a project whose title itself contains both "工作" and "冲刺" to verify title > path.
        let p_direct = Uuid::new_v4();
        items.push(QuickOpenItem {
            id: format!("project:{p_direct}"),
            kind: QuickOpenKind::Project,
            destination: QuickOpenDestination::Project(p_direct),
            title: "工作冲刺复盘".to_string(),
            breadcrumb: None,
            status: QuickOpenItemStatus::Active,
            count: Some(2),
            flagged: false,
            aliases: Vec::new(),
            recency_ms: None,
        });

        let res = filter_and_rank_quick_open(&items, "工作 冲刺");
        assert_eq!(res.len(), 3);
        assert_eq!(
            res[0].item.destination,
            QuickOpenDestination::Project(p_direct),
            "full title match must rank highest"
        );
        assert_eq!(
            res[1].item.destination,
            QuickOpenDestination::Folder(f_q4),
            "folder 'Q4 冲刺' (title + parent breadcrumb '工作') must rank above pure breadcrumb match"
        );
        assert_eq!(
            res[2].item.destination,
            QuickOpenDestination::Project(p_release),
            "breadcrumb '工作 / Q4 冲刺' must match multi-token Chinese query"
        );

        let tag_res = filter_and_rank_quick_open(&items, "场景 办公室");
        assert_eq!(tag_res.len(), 1);
        assert_eq!(
            tag_res[0].item.destination,
            QuickOpenDestination::Tag(t_office)
        );

        let none_res = filter_and_rank_quick_open(&items, "工作 不存在关键词");
        assert!(
            none_res.is_empty(),
            "AND semantics must reject partial token match"
        );
    }

    #[test]
    fn english_aliases_and_ascii_acronyms_match_and_rank_accurately() {
        let (mut items, _, _, _, _, _, _, _) = sample_workspace_items();
        // Add a project containing "ib" as a mid-word substring to prove acronym `ib` -> Inbox wins.
        let p_libra = Uuid::new_v4();
        items.push(QuickOpenItem {
            id: format!("project:{p_libra}"),
            kind: QuickOpenKind::Project,
            destination: QuickOpenDestination::Project(p_libra),
            title: "Libra 迁移".to_string(),
            breadcrumb: None,
            status: QuickOpenItemStatus::Active,
            count: Some(1),
            flagged: false,
            aliases: Vec::new(),
            recency_ms: None,
        });
        // Add a multi-word English project to test camelCase / multi-word acronym & word boundary.
        let p_qo = Uuid::new_v4();
        items.push(QuickOpenItem {
            id: format!("project:{p_qo}"),
            kind: QuickOpenKind::Project,
            destination: QuickOpenDestination::Project(p_qo),
            title: "Quick Open Tool".to_string(),
            breadcrumb: None,
            status: QuickOpenItemStatus::Active,
            count: Some(4),
            flagged: false,
            aliases: Vec::new(),
            recency_ms: None,
        });

        // Full English aliases
        for (alias, expected_view) in [
            ("inbox", BuiltInView::Inbox),
            ("projects", BuiltInView::Projects),
            ("tags", BuiltInView::Tags),
            ("forecast", BuiltInView::Forecast),
            ("flagged", BuiltInView::Flagged),
            ("review", BuiltInView::Review),
            ("perspectives", BuiltInView::Perspectives),
        ] {
            let ranked = filter_and_rank_quick_open(&items, alias);
            assert!(
                !ranked.is_empty(),
                "expected English alias '{alias}' to match"
            );
            assert_eq!(
                ranked[0].item.destination,
                QuickOpenDestination::BuiltInView(expected_view),
                "English alias '{alias}' should rank {expected_view:?} first"
            );
        }

        // Acronym `ib` -> Inbox beats mid-word substring `Libra`
        let ib = filter_and_rank_quick_open(&items, "ib");
        assert!(ib.len() >= 2);
        assert_eq!(
            ib[0].item.destination,
            QuickOpenDestination::BuiltInView(BuiltInView::Inbox)
        );
        assert_eq!(
            ib[1].item.destination,
            QuickOpenDestination::Project(p_libra)
        );

        // Acronym `td` -> Built-in「今天可做」(Today / Today Doable)
        let td = filter_and_rank_quick_open(&items, "td");
        assert!(!td.is_empty());
        assert_eq!(
            td[0].item.destination,
            QuickOpenDestination::Perspective(PerspectiveSelection::BuiltInTodayDoable)
        );

        // Multi-word acronym `qo` and word-boundary prefix `open` -> `Quick Open Tool`
        let qo = filter_and_rank_quick_open(&items, "qo");
        assert_eq!(qo[0].item.destination, QuickOpenDestination::Project(p_qo));
        let open = filter_and_rank_quick_open(&items, "open");
        assert_eq!(
            open[0].item.destination,
            QuickOpenDestination::Project(p_qo)
        );
    }

    #[test]
    fn ranking_strictly_orders_exact_prefix_word_substring_path_and_activity_status() {
        let id_exact = Uuid::new_v4();
        let id_prefix = Uuid::new_v4();
        let id_word_prefix = Uuid::new_v4();
        let id_substring = Uuid::new_v4();
        let id_path = Uuid::new_v4();

        let tier_items = vec![
            QuickOpenItem {
                id: "path".into(),
                kind: QuickOpenKind::Project,
                destination: QuickOpenDestination::Project(id_path),
                title: "杂项任务".into(),
                breadcrumb: Some("部门 / Alpha 规划".into()),
                status: QuickOpenItemStatus::Active,
                count: None,
                flagged: false,
                aliases: vec![],
                recency_ms: None,
            },
            QuickOpenItem {
                id: "sub".into(),
                kind: QuickOpenKind::Project,
                destination: QuickOpenDestination::Project(id_substring),
                title: "PreAlphaRelease".into(),
                breadcrumb: None,
                status: QuickOpenItemStatus::Active,
                count: None,
                flagged: false,
                aliases: vec![],
                recency_ms: None,
            },
            QuickOpenItem {
                id: "word".into(),
                kind: QuickOpenKind::Project,
                destination: QuickOpenDestination::Project(id_word_prefix),
                title: "2026 Alpha 冲刺".into(),
                breadcrumb: None,
                status: QuickOpenItemStatus::Active,
                count: None,
                flagged: false,
                aliases: vec![],
                recency_ms: None,
            },
            QuickOpenItem {
                id: "prefix".into(),
                kind: QuickOpenKind::Project,
                destination: QuickOpenDestination::Project(id_prefix),
                title: "Alpha 发布计划".into(),
                breadcrumb: None,
                status: QuickOpenItemStatus::Active,
                count: None,
                flagged: false,
                aliases: vec![],
                recency_ms: None,
            },
            QuickOpenItem {
                id: "exact".into(),
                kind: QuickOpenKind::Project,
                destination: QuickOpenDestination::Project(id_exact),
                title: "Alpha".into(),
                breadcrumb: None,
                status: QuickOpenItemStatus::Active,
                count: None,
                flagged: false,
                aliases: vec![],
                recency_ms: None,
            },
        ];

        let ranked = filter_and_rank_quick_open(&tier_items, "alpha");
        let order: Vec<&str> = ranked.iter().map(|m| m.item.id.as_str()).collect();
        // Note: "PreAlphaRelease" has camelCase boundary at `Alpha` so let's also check pure non-boundary substring:
        assert_eq!(order[0], "exact");
        assert_eq!(order[1], "prefix");
        assert!(
            order.iter().position(|&id| id == "word").unwrap()
                < order.iter().position(|&id| id == "path").unwrap()
        );
        assert_eq!(*order.last().unwrap(), "path");

        // Pure mid-word substring (no word boundary) vs word boundary vs path
        let non_boundary_items = vec![
            QuickOpenItem {
                id: "path".into(),
                kind: QuickOpenKind::Project,
                destination: QuickOpenDestination::Project(Uuid::new_v4()),
                title: "普通任务".into(),
                breadcrumb: Some("团队 / 发布中心".into()),
                status: QuickOpenItemStatus::Active,
                count: None,
                flagged: false,
                aliases: vec![],
                recency_ms: None,
            },
            QuickOpenItem {
                id: "substring".into(),
                kind: QuickOpenKind::Project,
                destination: QuickOpenDestination::Project(Uuid::new_v4()),
                title: "桌面端发布清单".into(),
                breadcrumb: None,
                status: QuickOpenItemStatus::Active,
                count: None,
                flagged: false,
                aliases: vec![],
                recency_ms: None,
            },
            QuickOpenItem {
                id: "prefix".into(),
                kind: QuickOpenKind::Project,
                destination: QuickOpenDestination::Project(Uuid::new_v4()),
                title: "发布流程".into(),
                breadcrumb: None,
                status: QuickOpenItemStatus::Active,
                count: None,
                flagged: false,
                aliases: vec![],
                recency_ms: None,
            },
            QuickOpenItem {
                id: "exact".into(),
                kind: QuickOpenKind::Project,
                destination: QuickOpenDestination::Project(Uuid::new_v4()),
                title: "发布".into(),
                breadcrumb: None,
                status: QuickOpenItemStatus::Active,
                count: None,
                flagged: false,
                aliases: vec![],
                recency_ms: None,
            },
        ];
        let zh_order: Vec<&str> = filter_and_rank_quick_open(&non_boundary_items, "发布")
            .into_iter()
            .map(|m| m.item.id.as_str())
            .collect();
        assert_eq!(zh_order, vec!["exact", "prefix", "substring", "path"]);

        // Status priority: Active > OnHold > Completed > Dropped
        let status_items = vec![
            QuickOpenItem {
                id: "dropped".into(),
                kind: QuickOpenKind::Project,
                destination: QuickOpenDestination::Project(Uuid::new_v4()),
                title: "年度废案".into(),
                breadcrumb: None,
                status: QuickOpenItemStatus::Dropped,
                count: Some(0),
                flagged: false,
                aliases: vec![],
                recency_ms: None,
            },
            QuickOpenItem {
                id: "completed".into(),
                kind: QuickOpenKind::Project,
                destination: QuickOpenDestination::Project(Uuid::new_v4()),
                title: "年度复盘".into(),
                breadcrumb: None,
                status: QuickOpenItemStatus::Completed,
                count: Some(0),
                flagged: false,
                aliases: vec![],
                recency_ms: None,
            },
            QuickOpenItem {
                id: "on_hold".into(),
                kind: QuickOpenKind::Project,
                destination: QuickOpenDestination::Project(Uuid::new_v4()),
                title: "年度规划".into(),
                breadcrumb: None,
                status: QuickOpenItemStatus::OnHold,
                count: Some(2),
                flagged: false,
                aliases: vec![],
                recency_ms: None,
            },
            QuickOpenItem {
                id: "active".into(),
                kind: QuickOpenKind::Project,
                destination: QuickOpenDestination::Project(Uuid::new_v4()),
                title: "年度目标".into(),
                breadcrumb: None,
                status: QuickOpenItemStatus::Active,
                count: Some(5),
                flagged: false,
                aliases: vec![],
                recency_ms: None,
            },
        ];
        let st_order: Vec<&str> = filter_and_rank_quick_open(&status_items, "年度")
            .into_iter()
            .map(|m| m.item.id.as_str())
            .collect();
        assert_eq!(st_order, vec!["active", "on_hold", "completed", "dropped"]);
    }

    #[test]
    fn state_query_change_resets_selection_and_scroll_and_arrows_wrap() {
        let mut state = QuickOpenState::new();
        state.open();
        assert!(state.is_open);
        assert!(state.request_focus);
        assert_eq!(state.selected_index, 0);

        state.move_selection_down(3);
        assert_eq!(state.selected_index, 1);
        state.move_selection_down(3);
        assert_eq!(state.selected_index, 2);
        state.move_selection_down(3);
        assert_eq!(state.selected_index, 0, "Down from last wraps to 0");
        state.move_selection_up(3);
        assert_eq!(state.selected_index, 2, "Up from 0 wraps to last");

        state.scroll_y = 140.0;
        state.set_query("项目");
        assert_eq!(state.selected_index, 0);
        assert_eq!(state.scroll_y, 0.0);

        // Empty list safety
        state.move_selection_down(0);
        state.move_selection_up(0);
        assert_eq!(state.selected_index, 0);
    }

    // -----------------------------------------------------------------------
    // CPUI Offscreen Integration Tests
    // -----------------------------------------------------------------------

    #[test]
    fn offscreen_closed_and_open_static_frames_keep_zero_repaint_for_30_frames() {
        let (items, ..) = sample_workspace_items();
        let mut target = Offscreen::new(960.0, 640.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(Theme::light());
        let mut app = QuickOpenHarnessApp::new(items);

        // Closed state: 30 consecutive frames must have repaint == false and zero modal geometry.
        let out0 = ctx.frame(&mut target, &mut app);
        assert!(out0.drawn);
        assert!(!out0.repaint);
        assert_eq!(app.state.card_rect().w, 0.0);

        for frame_idx in 0..30 {
            let out = ctx.frame(&mut target, &mut app);
            assert!(
                !out.repaint,
                "closed Quick Open frame #{frame_idx} must keep repaint == false"
            );
            assert_eq!(app.state.card_rect().w, 0.0);
        }

        // Open state: advance monotonic time briefly to settle CPUI's focus-ring entrance fade
        // on the auto-focused TextInput, then assert 30 consecutive static frames keep repaint == false.
        let mut sim_time = Instant::now();
        ctx.input.time = Some(sim_time);
        app.state.open();
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.state.is_open);
        assert!(
            !app.state.request_focus,
            "first frame must consume focus request"
        );
        assert!(app.state.card_rect().w > 300.0);

        for _ in 0..8 {
            sim_time += Duration::from_millis(120);
            ctx.input.time = Some(sim_time);
            let out = ctx.frame(&mut target, &mut app);
            assert!(out.drawn);
            if !out.repaint {
                break;
            }
        }

        for frame_idx in 0..30 {
            sim_time += Duration::from_millis(16);
            ctx.input.time = Some(sim_time);
            let out = ctx.frame(&mut target, &mut app);
            assert!(
                !out.repaint,
                "open static Quick Open frame #{frame_idx} must keep repaint == false"
            );
        }
    }

    #[test]
    fn offscreen_open_auto_focuses_search_input_and_filters_live_typing() {
        let (items, ..) = sample_workspace_items();
        let mut target = Offscreen::new(960.0, 640.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(Theme::light());
        let mut app = QuickOpenHarnessApp::new(items);

        let _ = ctx.frame(&mut target, &mut app);
        app.state.open();
        let _ = ctx.frame(&mut target, &mut app);
        assert!(!app.state.request_focus);

        // Move selection down to index 2, then type into the auto-focused search input.
        ctx.input.push_key(Key::Down);
        let _ = ctx.frame(&mut target, &mut app);
        ctx.input.push_key(Key::Down);
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.state.selected_index, 2);

        // Typing "forecast" directly (without clicking the input) proves auto-focus works,
        // and proves query change resets selected_index back to 0.
        ctx.input.text = "forecast".to_string();
        let _ = ctx.frame(&mut target, &mut app);
        ctx.input.text.clear();
        assert_eq!(app.state.query, "forecast");
        assert_eq!(app.state.selected_index, 0);

        // Pressing Enter navigates straight to Forecast!
        ctx.input.push_key(Key::Enter);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(!app.state.is_open);
        assert_eq!(
            app.actions,
            vec![QuickOpenAction::Navigate(
                QuickOpenDestination::BuiltInView(BuiltInView::Forecast)
            )]
        );
    }

    #[test]
    fn offscreen_arrow_keys_wrap_and_scroll_long_list_into_view() {
        let counts = sample_counts();
        let projects: Vec<ProjectSummary> = (1..=30u32)
            .map(|idx| {
                make_project(
                    Uuid::new_v4(),
                    &format!("冲刺任务项目-{idx:02}"),
                    None,
                    ProjectStatus::Active,
                    u64::from(idx),
                    (idx % 25) + 1,
                )
            })
            .collect();
        let items = build_quick_open_items(&QuickOpenIndexInput {
            counts: &counts,
            perspective_today_count: 0,
            perspectives: &[],
            perspective_counts: None,
            folders: &[],
            projects: &projects,
            tags: &[],
        });

        let mut target = Offscreen::new(960.0, 560.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(Theme::light());
        let mut app = QuickOpenHarnessApp::new(items);

        app.state.open();
        app.state.set_query("冲刺任务项目");
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.state.row_rects().len(), 30);
        assert!(app.state.scroll_y <= 1.0);

        // Step down 18 items so the highlighted row is well past the ~360px scroll viewport.
        for _ in 0..18 {
            ctx.input.push_key(Key::Down);
            let _ = ctx.frame(&mut target, &mut app);
        }
        // Settle one layout pass so scroll offset measurement reflects the latest scroll_into_view.
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.state.selected_index, 18);
        assert!(
            app.state.scroll_y > 100.0,
            "expected ArrowDown navigation in 30-item list to scroll viewport, got scroll_y = {}",
            app.state.scroll_y
        );
        let vp = app.state.list_viewport_rect();
        let sel_rect = app.state.row_rects()[18];
        assert!(
            sel_rect.y >= vp.y - 2.0 && sel_rect.bottom() <= vp.bottom() + 2.0,
            "selected row {sel_rect:?} must stay visible inside viewport {vp:?}"
        );

        // Wrap down past item 29 -> back to 0, verifying scroll returns near top.
        for _ in 0..12 {
            ctx.input.push_key(Key::Down);
            let _ = ctx.frame(&mut target, &mut app);
        }
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.state.selected_index, 0);
        assert!(
            app.state.scroll_y <= 24.0,
            "wrapping back to index 0 must scroll back to top, got scroll_y = {}",
            app.state.scroll_y
        );

        // Pressing Up from 0 wraps cleanly to the last item (29) and scrolls to the bottom.
        ctx.input.push_key(Key::Up);
        let _ = ctx.frame(&mut target, &mut app);
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.state.selected_index, 29);
        assert!(
            app.state.scroll_y > 200.0,
            "wrapping Up from 0 to 29 must scroll down to bottom, got scroll_y = {}",
            app.state.scroll_y
        );
    }

    #[test]
    fn offscreen_enter_navigates_to_selected_project_and_closes() {
        let (items, _, _, p_release, ..) = sample_workspace_items();
        let mut target = Offscreen::new(960.0, 640.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(Theme::light());
        let mut app = QuickOpenHarnessApp::new(items);

        app.state.open();
        app.state.set_query("桌面端发布");
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.state.row_rects().len(), 1);

        ctx.input.push_key(Key::Enter);
        let _ = ctx.frame(&mut target, &mut app);

        assert!(!app.state.is_open);
        assert_eq!(
            app.actions,
            vec![QuickOpenAction::Navigate(QuickOpenDestination::Project(
                p_release
            ))]
        );
    }

    #[test]
    fn offscreen_escape_and_backdrop_click_close_without_activating_underlying_ui() {
        let (items, ..) = sample_workspace_items();
        let mut target = Offscreen::new(960.0, 640.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(Theme::light());
        let mut app = QuickOpenHarnessApp::new(items);

        // Initial closed frame records the underlying button's rect.
        let _ = ctx.frame(&mut target, &mut app);
        let under_pt = rect_center(app.under_btn_rect);

        // 1. Escape dismissal.
        app.state.open();
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.state.is_open);

        ctx.input.push_key(Key::Escape);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(!app.state.is_open);
        assert_eq!(app.actions, vec![QuickOpenAction::Close]);

        // 2. Backdrop click directly over the underlying button dismisses without clicking through.
        app.actions.clear();
        app.state.open();
        let _ = ctx.frame(&mut target, &mut app);
        assert!(
            !app.state.card_rect().contains(under_pt.0, under_pt.1),
            "test precondition: underlying button should lie outside centered Quick Open card"
        );

        ctx.input.pointer = Some(under_pt);
        ctx.input.pressed = true;
        ctx.input.down = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(!app.state.is_open);
        assert_eq!(app.actions, vec![QuickOpenAction::Close]);

        ctx.input.pointer = Some(under_pt);
        ctx.input.released = true;
        ctx.input.down = false;
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.under_btn_clicks, 0,
            "dismissing Quick Open on dimmed backdrop must never click underlying widgets"
        );
    }

    #[test]
    fn offscreen_mouse_hover_and_click_row_navigates_and_closes() {
        let (items, ..) = sample_workspace_items();
        let mut target = Offscreen::new(960.0, 640.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(Theme::dark());
        let mut app = QuickOpenHarnessApp::new(items);

        app.state.open();
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.state.row_rects().len() >= 4);

        // Row index 2 is BuiltInView::Tags in the default empty-query list.
        let row2_pt = rect_center(app.state.row_rects()[2]);

        // Hover moves selection highlight smoothly to row 2.
        ctx.input.pointer = Some(row2_pt);
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.state.selected_index, 2);

        // Press + Release activates row 2 and closes modal.
        ctx.input.pointer = Some(row2_pt);
        ctx.input.pressed = true;
        ctx.input.down = true;
        let _ = ctx.frame(&mut target, &mut app);

        ctx.input.pointer = Some(row2_pt);
        ctx.input.released = true;
        ctx.input.down = false;
        let _ = ctx.frame(&mut target, &mut app);

        assert!(!app.state.is_open);
        assert_eq!(
            app.actions,
            vec![QuickOpenAction::Navigate(
                QuickOpenDestination::BuiltInView(BuiltInView::Tags)
            )]
        );
    }

    #[test]
    fn offscreen_light_dark_and_150_percent_dpi_fit_within_viewport_without_overflow() {
        let counts = sample_counts();
        let f_root = Uuid::new_v4();
        let f_mid = Uuid::new_v4();
        let f_leaf = Uuid::new_v4();
        let folders = vec![
            make_folder(f_root, "企业级核心业务与跨平台客户端研发中心", None),
            make_folder(f_mid, "桌面端原生架构演进与高性能渲染管线", Some(f_root)),
            make_folder(f_leaf, "2026 年度第四季度里程碑冲刺专项", Some(f_mid)),
        ];
        let mut long_proj = make_project(
            Uuid::new_v4(),
            "这是一个非常长的项目标题用于验证浅色深色主题与150%高DPI下的省略号安全截断效果",
            Some(f_leaf),
            ProjectStatus::OnHold,
            128,
            8,
        );
        long_proj.project.flagged = true;
        let items = build_quick_open_items(&QuickOpenIndexInput {
            counts: &counts,
            perspective_today_count: 145,
            perspectives: &[make_perspective(
                Uuid::new_v4(),
                "超长自定义透视名称验证高分屏不溢出不重叠测试",
            )],
            perspective_counts: None,
            folders: &folders,
            projects: &[long_proj],
            tags: &[make_tag(
                Uuid::new_v4(),
                "超长嵌套上下文标签名称验证胶囊与计数气泡不碰撞",
                None,
                TagStatus::OnHold,
                105,
            )],
        });

        let cases = [
            ("light-100%-default", Theme::light(), 1120.0, 740.0, 1.0),
            ("dark-100%-min-win", Theme::dark(), 840.0, 560.0, 1.0),
            ("light-150%-dpi", Theme::light(), 840.0, 560.0, 1.5),
            ("dark-150%-dpi", Theme::dark(), 1120.0, 740.0, 1.5),
        ];

        for (label, theme, vw, vh, scale) in cases {
            let mut target = Offscreen::new(vw, vh, scale).expect("offscreen");
            let mut ctx = Context::new(theme);
            let mut app = QuickOpenHarnessApp::new(items.clone());

            app.state.open();
            let _ = ctx.frame(&mut target, &mut app);
            let out = ctx.frame(&mut target, &mut app);
            assert!(out.drawn, "{label}: expected drawn frame");

            let card = app.state.card_rect();
            assert!(
                card.x >= QUICK_OPEN_VIEWPORT_MARGIN - 1.0
                    && card.y >= QUICK_OPEN_VIEWPORT_MARGIN - 1.0
                    && card.right() <= vw - QUICK_OPEN_VIEWPORT_MARGIN + 1.0
                    && card.bottom() <= vh - QUICK_OPEN_VIEWPORT_MARGIN + 1.0,
                "{label}: card {card:?} overflowed viewport ({vw}x{vh})"
            );

            let vp = app.state.list_viewport_rect();
            assert!(
                vp.w > 200.0 && vp.h > 80.0 && vp.right() <= card.right() + 1.0,
                "{label}: list viewport {vp:?} must stay strictly inside card {card:?}"
            );

            for (idx, row) in app.state.row_rects().iter().enumerate() {
                assert!(
                    row.w > 0.0 && row.x >= card.x - 1.0 && row.right() <= card.right() + 1.0,
                    "{label}: row #{idx} rect {row:?} overflowed card {card:?}"
                );
            }
        }
    }

    #[test]
    fn offscreen_empty_search_results_stays_open_on_enter_and_closes_on_escape() {
        let (items, ..) = sample_workspace_items();
        let mut target = Offscreen::new(960.0, 640.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(Theme::light());
        let mut app = QuickOpenHarnessApp::new(items);

        app.state.open();
        app.state.set_query("完全不存在的关键词xyz");
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.state.row_rects().is_empty());

        // Enter with zero matches must not panic or close.
        ctx.input.push_key(Key::Enter);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.state.is_open);
        assert!(app.actions.is_empty());

        // Escape still closes cleanly.
        ctx.input.push_key(Key::Escape);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(!app.state.is_open);
        assert_eq!(app.actions, vec![QuickOpenAction::Close]);
    }

    #[test]
    fn filter_supports_kind_labels_mixed_case_and_cycle_safe_folder_counts() {
        let counts = sample_counts();
        let f_a = Uuid::new_v4();
        let f_b = Uuid::new_v4();
        // Deliberately cyclic folder parents must never infinite-loop when building the index.
        let folders = vec![
            make_folder(f_a, "循环甲", Some(f_b)),
            make_folder(f_b, "循环乙", Some(f_a)),
        ];
        let p_in_a = make_project(
            Uuid::new_v4(),
            "环内项目",
            Some(f_a),
            ProjectStatus::Active,
            3,
            5,
        );
        let items = build_quick_open_items(&QuickOpenIndexInput {
            counts: &counts,
            perspective_today_count: 2,
            perspectives: &[],
            perspective_counts: None,
            folders: &folders,
            projects: &[p_in_a],
            tags: &[make_tag(Uuid::new_v4(), "深海", None, TagStatus::Active, 1)],
        });

        let folder_matches = filter_and_rank_quick_open(&items, "文件夹");
        assert_eq!(folder_matches.len(), 2);
        assert!(
            folder_matches
                .iter()
                .all(|m| m.item.kind == QuickOpenKind::Folder)
        );
        assert!(
            folder_matches.iter().all(|m| m.item.count == Some(1)),
            "cycle-safe recursive folder project count must terminate with count 1"
        );

        let upper_inbox = filter_and_rank_quick_open(&items, "INBOX");
        assert_eq!(
            upper_inbox[0].item.destination,
            QuickOpenDestination::BuiltInView(BuiltInView::Inbox)
        );
        let upper_td = filter_and_rank_quick_open(&items, "TD");
        assert_eq!(
            upper_td[0].item.destination,
            QuickOpenDestination::Perspective(PerspectiveSelection::BuiltInTodayDoable)
        );

        let tag_kind = filter_and_rank_quick_open(&items, "tag 深海");
        assert_eq!(tag_kind.len(), 1);
        assert_eq!(tag_kind[0].item.title, "深海");
    }

    #[test]
    fn offscreen_navigates_perspective_folder_tag_and_reopen_clears_previous_query() {
        let (items, _, f_q4, _, _, _, t_office, persp_fast) = sample_workspace_items();
        let mut target = Offscreen::new(960.0, 640.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(Theme::light());
        let mut app = QuickOpenHarnessApp::new(items);

        // 1. Navigate to custom perspective via Enter.
        app.state.open();
        app.state.set_query("快速行动");
        let _ = ctx.frame(&mut target, &mut app);
        ctx.input.push_key(Key::Enter);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(!app.state.is_open);
        assert_eq!(
            app.actions.last().copied(),
            Some(QuickOpenAction::Navigate(
                QuickOpenDestination::Perspective(PerspectiveSelection::Custom(persp_fast))
            ))
        );

        // 2. Re-opening clears stale query & navigates to Folder "Q4 冲刺".
        app.state.open();
        assert!(app.state.query.is_empty());
        assert_eq!(app.state.selected_index, 0);
        app.state.set_query("Q4 冲刺 文件夹");
        let _ = ctx.frame(&mut target, &mut app);
        ctx.input.push_key(Key::Enter);
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.actions.last().copied(),
            Some(QuickOpenAction::Navigate(QuickOpenDestination::Folder(
                f_q4
            )))
        );

        // 3. Navigate to nested Tag "场景 / 办公室" via Enter.
        app.state.open();
        app.state.set_query("场景 办公室");
        let _ = ctx.frame(&mut target, &mut app);
        ctx.input.push_key(Key::Enter);
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.actions.last().copied(),
            Some(QuickOpenAction::Navigate(QuickOpenDestination::Tag(
                t_office
            )))
        );
    }
}
