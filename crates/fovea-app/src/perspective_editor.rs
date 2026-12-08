//! OmniFocus 4-inspired visual custom perspective rule-tree & layout editor (`F-53`).
//!
//! Designed as a self-contained immediate-mode modal/panel module that renders strictly from
//! in-memory draft state ([`PerspectiveEditorState`]) with zero SQLite I/O, supports 100%
//! lossless round-tripping against `fovea-core`'s [`PerspectiveRule`] / [`PerspectiveSpec`]
//! AST, and emits typed [`PerspectiveEditorAction`] events for the host shell to persist.

use chrono::{Datelike, Duration, Local, NaiveDate};
use cpui::accesskit::Role;
use cpui::{Color, CursorIcon, Font, FontWeight, IconName, Key, Place, Rect, Style, Ui};
use fovea_core::{
    CreatePerspectiveInput, DOABLE_TODAY_TITLE, DateCondition, EstimateCondition, InsertPosition,
    MAX_PERSPECTIVE_RELATIVE_DAYS, MAX_PERSPECTIVE_RULE_DEPTH, Perspective, PerspectiveGroupBy,
    PerspectiveRule, PerspectiveSortBy, PerspectiveSpec, ProjectCondition, SortOrder,
    StatusCondition, TagCondition, TaskDateField, UpdatePerspectiveInput,
};
use uuid::Uuid;

use crate::theme::{
    COLOR_FLAGGED, COLOR_FORECAST, COLOR_INBOX, COLOR_PROJECTS, COLOR_TAGS, Palette,
};
use crate::widgets::{canvas_activated, focusable_button_canvas};

/// Stable dialog/overlay key identifying the custom perspective editor.
pub const PERSPECTIVE_EDITOR_DIALOG_KEY: &str = "fovea-perspective-editor";

/// Maximum nesting depth allowed when creating new nested condition groups via the editor UI
/// (guards against runaway horizontal indentation while still loading deeper persisted trees).
pub const MAX_EDITOR_NESTING_DEPTH: usize = 5;

/// Quick-pick duration presets (in minutes) shown in the estimated-duration condition editor.
pub const ESTIMATE_QUICK_PRESETS: [u32; 4] = [5, 15, 30, 60];

/// Quick-pick day presets shown for relative date windows (`next_days` / `last_days`).
pub const RELATIVE_DAYS_QUICK_PRESETS: [u32; 4] = [1, 3, 7, 14];

const COLOR_WHITE: Color = Color::hex(0xFFFFFF);

/// Stable per-session identifier assigned to each node in the visual rule tree so CPUI widget
/// state (text focus, hover, buttons) stays anchored when sibling nodes are added or removed.
pub type NodeId = u64;

// ---------------------------------------------------------------------------
// 1. Built-in Presets & Editor Enums
// ---------------------------------------------------------------------------

/// Practical starter templates offered when creating a new custom perspective.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PerspectivePreset {
    /// Blank actionable perspective (`可执行`).
    BlankAvailable,
    /// Copy of `fovea-core`'s built-in `今天可做` perspective.
    DoableTodayCopy,
    /// Quick wins (`可执行` AND `预计时长 ≤ 15 分钟`).
    QuickWins15m,
    /// High-priority flagged actions (`可执行` AND `已标旗`).
    FlaggedPriority,
    /// Actions due within the next 7 days (`可执行` AND `截止日期在未来 7 天内`).
    DueNext7Days,
}

impl PerspectivePreset {
    /// All built-in presets in display order.
    pub const ALL: [Self; 5] = [
        Self::BlankAvailable,
        Self::DoableTodayCopy,
        Self::QuickWins15m,
        Self::FlaggedPriority,
        Self::DueNext7Days,
    ];

    /// Short Simplified Chinese chip label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::BlankAvailable => "空白可执行透视",
            Self::DoableTodayCopy => "「今天可做」副本",
            Self::QuickWins15m => "短时快办（≤ 15 分钟）",
            Self::FlaggedPriority => "高优旗标动作",
            Self::DueNext7Days => "未来 7 天截止",
        }
    }

    /// Suggested default perspective title populated by [`PerspectiveEditorState::open_from_preset`].
    pub const fn default_title(self) -> &'static str {
        match self {
            Self::BlankAvailable => "自定义可执行透视",
            Self::DoableTodayCopy => "今天可做（副本）",
            Self::QuickWins15m => "短时快办",
            Self::FlaggedPriority => "高优旗标动作",
            Self::DueNext7Days => "未来 7 天截止",
        }
    }

    /// Builds the corresponding [`fovea_core::PerspectiveSpec`].
    pub fn to_spec(self) -> PerspectiveSpec {
        match self {
            Self::BlankAvailable => PerspectiveSpec {
                rule: PerspectiveRule::all([PerspectiveRule::Status(StatusCondition::Available)]),
                group_by: PerspectiveGroupBy::None,
                sort_by: PerspectiveSortBy::Manual,
                sort_order: SortOrder::Asc,
            },
            Self::DoableTodayCopy => PerspectiveSpec::doable_today(),
            Self::QuickWins15m => PerspectiveSpec {
                rule: PerspectiveRule::all([
                    PerspectiveRule::Status(StatusCondition::Available),
                    PerspectiveRule::Estimate(EstimateCondition::AtMost(15)),
                ]),
                group_by: PerspectiveGroupBy::None,
                sort_by: PerspectiveSortBy::Estimate,
                sort_order: SortOrder::Asc,
            },
            Self::FlaggedPriority => PerspectiveSpec {
                rule: PerspectiveRule::all([
                    PerspectiveRule::Status(StatusCondition::Available),
                    PerspectiveRule::Flagged(true),
                ]),
                group_by: PerspectiveGroupBy::Due,
                sort_by: PerspectiveSortBy::Due,
                sort_order: SortOrder::Asc,
            },
            Self::DueNext7Days => PerspectiveSpec {
                rule: PerspectiveRule::all([
                    PerspectiveRule::Status(StatusCondition::Available),
                    PerspectiveRule::date(TaskDateField::Due, DateCondition::NextDays(7)),
                ]),
                group_by: PerspectiveGroupBy::Due,
                sort_by: PerspectiveSortBy::Due,
                sort_order: SortOrder::Asc,
            },
        }
    }
}

/// Whether the editor is creating a brand-new perspective or updating an existing database row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PerspectiveEditorMode {
    Create,
    Edit(Uuid),
}

/// Boolean combinator selectable on any composite rule node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GroupCombinator {
    All,
    Any,
    Not,
}

impl GroupCombinator {
    pub const ALL: [Self; 3] = [Self::All, Self::Any, Self::Not];

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::All => "全部条件",
            Self::Any => "任一条件",
            Self::Not => "不满足",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::All => "满足以下全部条件 (AND)",
            Self::Any => "满足以下任一条件 (OR)",
            Self::Not => "不满足以下条件 (NOT)",
        }
    }
}

/// High-level leaf condition category matching all 6 leaf variants of [`PerspectiveRule`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LeafKind {
    Status,
    Flagged,
    Tags,
    Project,
    Estimate,
    Date,
}

impl LeafKind {
    pub const ALL: [Self; 6] = [
        Self::Status,
        Self::Flagged,
        Self::Tags,
        Self::Project,
        Self::Estimate,
        Self::Date,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Status => "状态",
            Self::Flagged => "旗标",
            Self::Tags => "标签",
            Self::Project => "项目",
            Self::Estimate => "预计时长",
            Self::Date => "日期",
        }
    }

    pub const fn icon(self) -> IconName {
        match self {
            Self::Status => IconName::Check,
            Self::Flagged => IconName::Flag,
            Self::Tags => IconName::Tag,
            Self::Project => IconName::Folder,
            Self::Estimate => IconName::Clock,
            Self::Date => IconName::Calendar,
        }
    }
}

/// Tag leaf matching mode (`TagCondition`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TagMatchMode {
    AnyOf,
    AllOf,
    NoneOf,
    Untagged,
}

impl TagMatchMode {
    pub const ALL: [Self; 4] = [Self::AnyOf, Self::AllOf, Self::NoneOf, Self::Untagged];

    pub const fn label(self) -> &'static str {
        match self {
            Self::AnyOf => "带有任一标签",
            Self::AllOf => "带有全部标签",
            Self::NoneOf => "不带这些标签",
            Self::Untagged => "无标签",
        }
    }
}

/// Project leaf matching mode (`ProjectCondition`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProjectMatchMode {
    AnyOf,
    Inbox,
}

impl ProjectMatchMode {
    pub const ALL: [Self; 2] = [Self::AnyOf, Self::Inbox];

    pub const fn label(self) -> &'static str {
        match self {
            Self::AnyOf => "属于任一项目",
            Self::Inbox => "在收件箱",
        }
    }
}

/// Estimated-duration matching mode (`EstimateCondition`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EstimateMatchMode {
    AtMost,
    AtLeast,
    Between,
    Missing,
}

impl EstimateMatchMode {
    pub const ALL: [Self; 4] = [Self::AtMost, Self::AtLeast, Self::Between, Self::Missing];

    pub const fn label(self) -> &'static str {
        match self {
            Self::AtMost => "不超过 (≤)",
            Self::AtLeast => "至少 (≥)",
            Self::Between => "时长区间",
            Self::Missing => "未设置",
        }
    }
}

/// Date leaf comparison mode covering all 11 variants of [`DateCondition`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DateMatchMode {
    Exists,
    Missing,
    Today,
    Overdue,
    DueSoon,
    NextDays,
    LastDays,
    Before,
    On,
    After,
    Between,
}

impl DateMatchMode {
    const DUE_OPTIONS: &'static [Self] = &[
        Self::Today,
        Self::Overdue,
        Self::DueSoon,
        Self::NextDays,
        Self::LastDays,
        Self::Before,
        Self::On,
        Self::After,
        Self::Between,
        Self::Exists,
        Self::Missing,
    ];

    const GENERAL_OPTIONS: &'static [Self] = &[
        Self::Today,
        Self::NextDays,
        Self::LastDays,
        Self::Before,
        Self::On,
        Self::After,
        Self::Between,
        Self::Exists,
        Self::Missing,
    ];

    /// Returns all comparison modes valid for `field` (`Overdue` & `DueSoon` only apply to `Due`).
    pub const fn options_for(field: TaskDateField) -> &'static [Self] {
        match field {
            TaskDateField::Due => Self::DUE_OPTIONS,
            TaskDateField::Planned
            | TaskDateField::Defer
            | TaskDateField::Completed
            | TaskDateField::Created
            | TaskDateField::Modified => Self::GENERAL_OPTIONS,
        }
    }

    /// Returns `true` for instant comparators valid only on [`TaskDateField::Due`].
    pub const fn requires_due_field(self) -> bool {
        matches!(self, Self::Overdue | Self::DueSoon)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Exists => "已设置",
            Self::Missing => "未设置",
            Self::Today => "今天",
            Self::Overdue => "已逾期",
            Self::DueSoon => "即将到期",
            Self::NextDays => "未来 N 天",
            Self::LastDays => "过去 N 天",
            Self::Before => "早于日期",
            Self::On => "等于日期",
            Self::After => "晚于日期",
            Self::Between => "日期区间",
        }
    }
}

// ---------------------------------------------------------------------------
// 2. Lossless Rule Tree Draft AST
// ---------------------------------------------------------------------------

/// One editable node in the visual rule tree, mirroring [`PerspectiveRule`] 1-to-1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleDraftNode {
    pub id: NodeId,
    pub kind: RuleDraftKind,
}

/// Variant payload of [`RuleDraftNode`], keeping live text buffers for numeric/date inputs so
/// mid-edit keystrokes are never overwritten while preserving 100% lossless AST round-trips.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleDraftKind {
    All(Vec<RuleDraftNode>),
    Any(Vec<RuleDraftNode>),
    Not(Box<RuleDraftNode>),
    Status(StatusCondition),
    Flagged(bool),
    Tags {
        mode: TagMatchMode,
        tag_ids: Vec<Uuid>,
    },
    Project {
        mode: ProjectMatchMode,
        project_ids: Vec<Uuid>,
    },
    Estimate {
        mode: EstimateMatchMode,
        minutes_text: String,
        max_minutes_text: String,
    },
    Date {
        field: TaskDateField,
        mode: DateMatchMode,
        days_text: String,
        date_text: String,
        end_date_text: String,
    },
}

impl RuleDraftKind {
    /// Returns the [`GroupCombinator`] when this node is a boolean composite (`All`/`Any`/`Not`).
    pub const fn combinator(&self) -> Option<GroupCombinator> {
        match self {
            Self::All(_) => Some(GroupCombinator::All),
            Self::Any(_) => Some(GroupCombinator::Any),
            Self::Not(_) => Some(GroupCombinator::Not),
            _ => None,
        }
    }

    /// Returns the [`LeafKind`] when this node is a leaf condition.
    pub const fn leaf_kind(&self) -> Option<LeafKind> {
        match self {
            Self::Status(_) => Some(LeafKind::Status),
            Self::Flagged(_) => Some(LeafKind::Flagged),
            Self::Tags { .. } => Some(LeafKind::Tags),
            Self::Project { .. } => Some(LeafKind::Project),
            Self::Estimate { .. } => Some(LeafKind::Estimate),
            Self::Date { .. } => Some(LeafKind::Date),
            Self::All(_) | Self::Any(_) | Self::Not(_) => None,
        }
    }

    /// Builds a clean default leaf variant for `leaf_kind`.
    pub fn default_for_leaf(leaf_kind: LeafKind) -> Self {
        let today = Local::now().date_naive();
        let today_str = format_ymd(today);
        let next_week_str =
            format_ymd(today.checked_add_signed(Duration::days(7)).unwrap_or(today));
        match leaf_kind {
            LeafKind::Status => Self::Status(StatusCondition::Available),
            LeafKind::Flagged => Self::Flagged(true),
            LeafKind::Tags => Self::Tags {
                mode: TagMatchMode::AnyOf,
                tag_ids: Vec::new(),
            },
            LeafKind::Project => Self::Project {
                mode: ProjectMatchMode::AnyOf,
                project_ids: Vec::new(),
            },
            LeafKind::Estimate => Self::Estimate {
                mode: EstimateMatchMode::AtMost,
                minutes_text: "15".to_string(),
                max_minutes_text: "30".to_string(),
            },
            LeafKind::Date => Self::Date {
                field: TaskDateField::Due,
                mode: DateMatchMode::NextDays,
                days_text: "7".to_string(),
                date_text: today_str,
                end_date_text: next_week_str,
            },
        }
    }
}

impl RuleDraftNode {
    /// Returns the maximum tree depth starting from this node (leaf = 1).
    pub fn max_depth(&self) -> usize {
        match &self.kind {
            RuleDraftKind::All(children) | RuleDraftKind::Any(children) => {
                1 + children.iter().map(Self::max_depth).max().unwrap_or(0)
            }
            RuleDraftKind::Not(child) => 1 + child.max_depth(),
            _ => 1,
        }
    }

    /// Finds the 1-based depth of `target_id` within this subtree.
    pub fn find_depth(&self, target_id: NodeId, current_depth: usize) -> Option<usize> {
        if self.id == target_id {
            return Some(current_depth);
        }
        match &self.kind {
            RuleDraftKind::All(children) | RuleDraftKind::Any(children) => children
                .iter()
                .find_map(|child| child.find_depth(target_id, current_depth + 1)),
            RuleDraftKind::Not(child) => child.find_depth(target_id, current_depth + 1),
            _ => None,
        }
    }

    /// Converts this draft subtree into a validated [`PerspectiveRule`], rejecting empty groups,
    /// malformed numbers/dates, inverted ranges, and invalid field/comparator combinations with
    /// actionable Simplified Chinese messages.
    fn to_core_rule(&self, depth: usize) -> Result<PerspectiveRule, String> {
        if depth > MAX_PERSPECTIVE_RULE_DEPTH {
            return Err(format!(
                "条件组嵌套层级超过最大限制（最多 {MAX_PERSPECTIVE_RULE_DEPTH} 层）。"
            ));
        }
        match &self.kind {
            RuleDraftKind::All(children) => {
                if children.is_empty() {
                    return Err(
                        "「全部条件」组不能为空，请至少添加一条筛选条件或删除该空条件组。"
                            .to_string(),
                    );
                }
                let rules = children
                    .iter()
                    .map(|child| child.to_core_rule(depth + 1))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(PerspectiveRule::All(rules))
            }
            RuleDraftKind::Any(children) => {
                if children.is_empty() {
                    return Err(
                        "「任一条件」组不能为空，请至少添加一条筛选条件或删除该空条件组。"
                            .to_string(),
                    );
                }
                let rules = children
                    .iter()
                    .map(|child| child.to_core_rule(depth + 1))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(PerspectiveRule::Any(rules))
            }
            RuleDraftKind::Not(child) => {
                let inner = child.to_core_rule(depth + 1)?;
                Ok(PerspectiveRule::Not(Box::new(inner)))
            }
            RuleDraftKind::Status(status) => Ok(PerspectiveRule::Status(*status)),
            RuleDraftKind::Flagged(flagged) => Ok(PerspectiveRule::Flagged(*flagged)),
            RuleDraftKind::Tags { mode, tag_ids } => {
                let condition = match mode {
                    TagMatchMode::AnyOf => TagCondition::AnyOf(tag_ids.clone()),
                    TagMatchMode::AllOf => TagCondition::AllOf(tag_ids.clone()),
                    TagMatchMode::NoneOf => TagCondition::NoneOf(tag_ids.clone()),
                    TagMatchMode::Untagged => TagCondition::Untagged,
                };
                Ok(PerspectiveRule::Tags(condition))
            }
            RuleDraftKind::Project { mode, project_ids } => {
                let condition = match mode {
                    ProjectMatchMode::AnyOf => ProjectCondition::AnyOf(project_ids.clone()),
                    ProjectMatchMode::Inbox => ProjectCondition::Inbox,
                };
                Ok(PerspectiveRule::Project(condition))
            }
            RuleDraftKind::Estimate {
                mode,
                minutes_text,
                max_minutes_text,
            } => {
                let condition = match mode {
                    EstimateMatchMode::Missing => EstimateCondition::Missing,
                    EstimateMatchMode::AtMost => {
                        let minutes = parse_non_negative_u32(minutes_text, "预计时长分钟数")?;
                        EstimateCondition::AtMost(minutes)
                    }
                    EstimateMatchMode::AtLeast => {
                        let minutes = parse_non_negative_u32(minutes_text, "预计时长分钟数")?;
                        EstimateCondition::AtLeast(minutes)
                    }
                    EstimateMatchMode::Between => {
                        let min = parse_non_negative_u32(minutes_text, "预计时长下限")?;
                        let max = parse_non_negative_u32(max_minutes_text, "预计时长上限")?;
                        if min > max {
                            return Err(format!(
                                "预计时长区间无效：下限（{min} 分钟）不能大于上限（{max} 分钟）。"
                            ));
                        }
                        EstimateCondition::Between { min, max }
                    }
                };
                Ok(PerspectiveRule::Estimate(condition))
            }
            RuleDraftKind::Date {
                field,
                mode,
                days_text,
                date_text,
                end_date_text,
            } => {
                if mode.requires_due_field() && *field != TaskDateField::Due {
                    return Err(format!(
                        "「{}」仅适用于「截止日期」，不能用于「{}」。",
                        mode.label(),
                        field.label_zh()
                    ));
                }
                let condition = match mode {
                    DateMatchMode::Exists => DateCondition::Exists,
                    DateMatchMode::Missing => DateCondition::Missing,
                    DateMatchMode::Today => DateCondition::Today,
                    DateMatchMode::Overdue => DateCondition::Overdue,
                    DateMatchMode::DueSoon => DateCondition::DueSoon,
                    DateMatchMode::NextDays => {
                        let days = parse_relative_days(days_text, "未来天数")?;
                        DateCondition::NextDays(days)
                    }
                    DateMatchMode::LastDays => {
                        let days = parse_relative_days(days_text, "过去天数")?;
                        DateCondition::LastDays(days)
                    }
                    DateMatchMode::Before => {
                        DateCondition::Before(parse_strict_ymd(date_text, "日期")?)
                    }
                    DateMatchMode::On => DateCondition::On(parse_strict_ymd(date_text, "日期")?),
                    DateMatchMode::After => {
                        DateCondition::After(parse_strict_ymd(date_text, "日期")?)
                    }
                    DateMatchMode::Between => {
                        let start = parse_strict_ymd(date_text, "起始日期")?;
                        let end = parse_strict_ymd(end_date_text, "结束日期")?;
                        if start > end {
                            return Err(format!(
                                "日期区间无效：起始日期（{}）不能晚于结束日期（{}）。",
                                format_ymd(start),
                                format_ymd(end)
                            ));
                        }
                        DateCondition::Between { start, end }
                    }
                };
                Ok(PerspectiveRule::Date {
                    field: *field,
                    condition,
                })
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Validated Output Payload & Host Context / Actions
// ---------------------------------------------------------------------------

/// Validated, storage-ready perspective definition exported by
/// [`PerspectiveEditorState::to_validated_payload`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedPerspectivePayload {
    /// `Some(id)` when editing an existing perspective; `None` when creating a new one.
    pub editing_id: Option<Uuid>,
    /// Trimmed non-empty perspective title.
    pub title: String,
    /// Optional icon preserved from an edited perspective (or `None` for new perspectives).
    pub icon: Option<String>,
    /// Fully validated `fovea-core` [`PerspectiveSpec`] (rule tree + grouping + sorting).
    pub spec: PerspectiveSpec,
    /// Versioned canonical JSON encoded by [`PerspectiveSpec::filter_rules_json`].
    pub filter_rules_json: String,
    /// Nullable SQLite `perspectives.group_by` column value (`None` for `PerspectiveGroupBy::None`).
    pub group_by: Option<String>,
    /// Nullable SQLite `perspectives.sort_by` column value (`None` for `PerspectiveSortBy::Manual`).
    pub sort_by: Option<String>,
    /// Sort direction (`Asc` / `Desc`).
    pub sort_order: SortOrder,
}

impl ValidatedPerspectivePayload {
    /// Builds a [`CreatePerspectiveInput`] ready for `Storage::create_perspective`.
    pub fn to_create_input(&self, position: InsertPosition) -> CreatePerspectiveInput {
        CreatePerspectiveInput {
            title: self.title.clone(),
            icon: self.icon.clone(),
            filter_rules_json: self.filter_rules_json.clone(),
            group_by: self.group_by.clone(),
            sort_by: self.sort_by.clone(),
            sort_order: self.sort_order,
            position,
        }
    }

    /// Builds an [`UpdatePerspectiveInput`] ready for `Storage::update_perspective`.
    pub fn to_update_input(&self) -> UpdatePerspectiveInput {
        UpdatePerspectiveInput {
            title: Some(self.title.clone()),
            icon: None,
            filter_rules_json: Some(self.filter_rules_json.clone()),
            group_by: Some(self.group_by.clone()),
            sort_by: Some(self.sort_by.clone()),
            sort_order: Some(self.sort_order),
        }
    }
}

/// Workspace context supplied by the host shell when rendering the perspective editor.
#[derive(Debug, Clone, Copy)]
pub struct PerspectiveEditorContext<'a> {
    /// Available workspace tags as `(tag_id, display_title)` pairs.
    pub available_tags: &'a [(Uuid, String)],
    /// Available workspace projects as `(project_id, display_title)` pairs.
    pub available_projects: &'a [(Uuid, String)],
    /// Live number of workspace actions matching the current draft rules (computed by host).
    pub preview_match_count: usize,
}

/// Typed deferred action emitted by [`render_perspective_editor_modal`] and
/// [`render_perspective_editor_panel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PerspectiveEditorAction {
    /// User clicked Save and all validation checks passed.
    Save(ValidatedPerspectivePayload),
    /// User completed the two-step delete confirmation for an existing perspective.
    Delete(Uuid),
    /// User closed/cancelled the editor (Cancel button, close `×`, or `Esc`).
    Cancel,
    /// Draft rules, title, grouping, or sorting changed (host may recompute `preview_match_count`).
    DraftChanged,
}

// ---------------------------------------------------------------------------
// 4. PerspectiveEditorState (Lossless Draft State Machine)
// ---------------------------------------------------------------------------

/// Complete in-memory draft state for creating or editing a custom perspective.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerspectiveEditorState {
    /// Whether the editor modal is currently visible.
    pub is_open: bool,
    /// Create vs Edit(Uuid) mode.
    pub mode: PerspectiveEditorMode,
    /// Live perspective title buffer (supports Chinese IME input).
    pub title: String,
    /// Optional icon preserved verbatim across edits.
    pub icon: Option<String>,
    /// Root node of the visual rule tree (maps 1-to-1 to [`PerspectiveRule`]).
    pub root: RuleDraftNode,
    /// Selected grouping dimension.
    pub group_by: PerspectiveGroupBy,
    /// Selected sort key.
    pub sort_by: PerspectiveSortBy,
    /// Selected sort direction (`Asc` / `Desc`).
    pub sort_order: SortOrder,
    /// Two-step delete confirmation armed flag (Edit mode only).
    pub confirming_delete: bool,
    /// Latest Simplified Chinese validation error blocking save, if any.
    pub validation_error: Option<String>,
    next_node_id: NodeId,
}

impl Default for PerspectiveEditorState {
    fn default() -> Self {
        let mut state = Self::open_create();
        state.is_open = false;
        state
    }
}

impl PerspectiveEditorState {
    /// Opens a fresh editor in Create mode initialized with [`PerspectivePreset::BlankAvailable`]
    /// and an empty title ready for user input.
    pub fn open_create() -> Self {
        let spec = PerspectivePreset::BlankAvailable.to_spec();
        let mut next_id = 1;
        let root = rule_to_draft(&spec.rule, &mut next_id);
        Self {
            is_open: true,
            mode: PerspectiveEditorMode::Create,
            title: String::new(),
            icon: None,
            root,
            group_by: spec.group_by,
            sort_by: spec.sort_by,
            sort_order: spec.sort_order,
            confirming_delete: false,
            validation_error: None,
            next_node_id: next_id,
        }
    }

    /// Opens a fresh editor in Create mode pre-populated from a built-in [`PerspectivePreset`].
    pub fn open_from_preset(preset: PerspectivePreset) -> Self {
        Self::open_from_spec(preset.default_title(), None, preset.to_spec())
    }

    /// Opens a fresh editor in Create mode pre-populated from an explicit title, optional icon,
    /// and validated [`PerspectiveSpec`] (for example from a quick-starter preset card).
    pub fn open_from_spec(
        title: impl Into<String>,
        icon: Option<String>,
        spec: PerspectiveSpec,
    ) -> Self {
        let mut next_id = 1;
        let root = rule_to_draft(&spec.rule, &mut next_id);
        Self {
            is_open: true,
            mode: PerspectiveEditorMode::Create,
            title: title.into(),
            icon,
            root,
            group_by: spec.group_by,
            sort_by: spec.sort_by,
            sort_order: spec.sort_order,
            confirming_delete: false,
            validation_error: None,
            next_node_id: next_id,
        }
    }

    /// Opens an existing [`Perspective`] row in Edit mode, losslessly decoding its rule tree,
    /// grouping, sorting, title, and icon via `fovea-core`'s strict codec.
    pub fn open_edit(perspective: &Perspective) -> Result<Self, String> {
        let spec = PerspectiveSpec::from_perspective(perspective)
            .map_err(|err| format!("无法解析透视「{}」的规则配置：{err}", perspective.title))?;
        let mut next_id = 1;
        let root = rule_to_draft(&spec.rule, &mut next_id);
        Ok(Self {
            is_open: true,
            mode: PerspectiveEditorMode::Edit(perspective.id),
            title: perspective.title.clone(),
            icon: perspective.icon.clone(),
            root,
            group_by: spec.group_by,
            sort_by: spec.sort_by,
            sort_order: spec.sort_order,
            confirming_delete: false,
            validation_error: None,
            next_node_id: next_id,
        })
    }

    /// Replaces the current draft rule tree and layout with a built-in [`PerspectivePreset`].
    /// In Create mode, also updates the title if it is empty or matches another preset's default.
    pub fn apply_preset(&mut self, preset: PerspectivePreset) {
        let spec = preset.to_spec();
        self.root = rule_to_draft(&spec.rule, &mut self.next_node_id);
        self.group_by = spec.group_by;
        self.sort_by = spec.sort_by;
        self.sort_order = spec.sort_order;
        self.validation_error = None;
        if matches!(self.mode, PerspectiveEditorMode::Create) {
            let trimmed = self.title.trim();
            let is_default_or_empty = trimmed.is_empty()
                || trimmed == DOABLE_TODAY_TITLE
                || PerspectivePreset::ALL
                    .iter()
                    .any(|p| p.default_title() == trimmed);
            if is_default_or_empty {
                self.title = preset.default_title().to_string();
            }
        }
    }

    /// Closes the editor modal and clears transient confirmation/error flags.
    pub fn close(&mut self) {
        self.is_open = false;
        self.confirming_delete = false;
        self.validation_error = None;
    }

    /// Returns `Some(id)` when editing an existing perspective, or `None` when creating a new one.
    pub const fn editing_perspective_id(&self) -> Option<Uuid> {
        match self.mode {
            PerspectiveEditorMode::Create => None,
            PerspectiveEditorMode::Edit(id) => Some(id),
        }
    }

    /// Returns `true` when editing an existing perspective.
    pub const fn is_editing(&self) -> bool {
        matches!(self.mode, PerspectiveEditorMode::Edit(_))
    }

    /// Arms two-step delete confirmation (only has effect in Edit mode).
    pub fn begin_delete_confirm(&mut self) {
        if self.is_editing() {
            self.confirming_delete = true;
        }
    }

    /// Disarms two-step delete confirmation without closing the editor.
    pub fn cancel_delete_confirm(&mut self) {
        self.confirming_delete = false;
    }

    /// Confirms deletion when armed in Edit mode, returning `Some(perspective_id)` and disarming.
    pub fn confirm_delete(&mut self) -> Option<Uuid> {
        if !self.confirming_delete {
            return None;
        }
        let id = self.editing_perspective_id()?;
        self.confirming_delete = false;
        Some(id)
    }

    /// Returns the 1-based depth of `node_id` in the draft tree, if present.
    pub fn node_depth(&self, node_id: NodeId) -> Option<usize> {
        self.root.find_depth(node_id, 1)
    }

    /// Returns the current maximum depth of the draft rule tree.
    pub fn max_depth(&self) -> usize {
        self.root.max_depth()
    }

    /// Builds a validated [`PerspectiveSpec`] from the current draft rule tree and layout
    /// (independent of whether `title` is filled), useful for live match-count preview.
    pub fn try_build_spec(&self) -> Result<PerspectiveSpec, String> {
        let rule = self.root.to_core_rule(1)?;
        let spec = PerspectiveSpec {
            rule,
            group_by: self.group_by,
            sort_by: self.sort_by,
            sort_order: self.sort_order,
        };
        spec.validate()
            .map_err(|err| format!("透视规则校验失败：{err}"))?;
        Ok(spec)
    }

    /// Validates the title, rule tree, grouping, sorting, and `fovea-core` JSON round-trip,
    /// returning a storage-ready [`ValidatedPerspectivePayload`] or a clear Chinese error message.
    pub fn to_validated_payload(&self) -> Result<ValidatedPerspectivePayload, String> {
        let title = self.title.trim();
        if title.is_empty() {
            return Err("透视名称不能为空，请输入透视标题。".to_string());
        }

        let spec = self.try_build_spec()?;
        let filter_rules_json = spec
            .filter_rules_json()
            .map_err(|err| format!("规则编码失败：{err}"))?;
        let group_by = spec.group_by.to_column().map(str::to_string);
        let sort_by = spec.sort_by.to_column().map(str::to_string);

        // Verify strict decode round-trip through `fovea-core` before accepting submission.
        PerspectiveSpec::from_columns(
            &filter_rules_json,
            group_by.as_deref(),
            sort_by.as_deref(),
            spec.sort_order,
        )
        .map_err(|err| format!("透视配置校验未通过：{err}"))?;

        Ok(ValidatedPerspectivePayload {
            editing_id: self.editing_perspective_id(),
            title: title.to_string(),
            icon: self.icon.clone(),
            spec,
            filter_rules_json,
            group_by,
            sort_by,
            sort_order: self.sort_order,
        })
    }

    /// Appends a new leaf condition inside the composite group identified by `parent_id`.
    ///
    /// For a [`RuleDraftKind::Not`] node whose child is a single leaf, promotes the child into an
    /// `All([existing, new_leaf])` group (respecting [`MAX_PERSPECTIVE_RULE_DEPTH`]) so users can
    /// seamlessly negate multiple conditions.
    pub fn add_leaf_to_group(&mut self, parent_id: NodeId, leaf_kind: LeafKind) -> Option<NodeId> {
        let parent_depth = self.node_depth(parent_id)?;
        if parent_depth >= MAX_PERSPECTIVE_RULE_DEPTH {
            return None;
        }
        let new_id = self.alloc_id();
        let new_leaf = RuleDraftNode {
            id: new_id,
            kind: RuleDraftKind::default_for_leaf(leaf_kind),
        };
        let extra_group_id = self.alloc_id();
        let added = add_child_to_node(
            &mut self.root,
            parent_id,
            new_leaf,
            extra_group_id,
            parent_depth,
            MAX_PERSPECTIVE_RULE_DEPTH,
        );
        added.then_some(new_id)
    }

    /// Appends a new nested boolean group (pre-populated with one default `Available` leaf so it
    /// starts valid) inside `parent_id`, respecting [`MAX_EDITOR_NESTING_DEPTH`].
    pub fn add_nested_group(
        &mut self,
        parent_id: NodeId,
        combinator: GroupCombinator,
    ) -> Option<NodeId> {
        let parent_depth = self.node_depth(parent_id)?;
        if parent_depth >= MAX_EDITOR_NESTING_DEPTH {
            return None;
        }
        let group_id = self.alloc_id();
        let seed_leaf = RuleDraftNode {
            id: self.alloc_id(),
            kind: RuleDraftKind::Status(StatusCondition::Available),
        };
        let group_kind = match combinator {
            GroupCombinator::All => RuleDraftKind::All(vec![seed_leaf]),
            GroupCombinator::Any => RuleDraftKind::Any(vec![seed_leaf]),
            GroupCombinator::Not => RuleDraftKind::Not(Box::new(seed_leaf)),
        };
        let new_group = RuleDraftNode {
            id: group_id,
            kind: group_kind,
        };
        let extra_wrapper_id = self.alloc_id();
        let added = add_child_to_node(
            &mut self.root,
            parent_id,
            new_group,
            extra_wrapper_id,
            parent_depth,
            MAX_EDITOR_NESTING_DEPTH,
        );
        added.then_some(group_id)
    }

    /// Switches a composite group node between `All`, `Any`, and `Not` without discarding children.
    pub fn set_group_combinator(&mut self, node_id: NodeId, combinator: GroupCombinator) -> bool {
        let fallback_leaf_id = self.alloc_id();
        let wrapper_id = self.alloc_id();
        update_node_combinator(
            &mut self.root,
            node_id,
            combinator,
            fallback_leaf_id,
            wrapper_id,
        )
    }

    /// Switches a leaf node's condition type to `leaf_kind`.
    pub fn set_leaf_kind(&mut self, node_id: NodeId, leaf_kind: LeafKind) -> bool {
        update_leaf_kind(&mut self.root, node_id, leaf_kind)
    }

    /// Removes a non-root node from its parent `All` / `Any` group.
    pub fn remove_node(&mut self, node_id: NodeId) -> bool {
        if self.root.id == node_id {
            return false;
        }
        remove_child_node(&mut self.root, node_id)
    }

    /// Wraps the current root node inside a new boolean group (`All` / `Any` / `Not`).
    pub fn wrap_root_in_group(&mut self, combinator: GroupCombinator) {
        let placeholder = RuleDraftNode {
            id: 0,
            kind: RuleDraftKind::Status(StatusCondition::Available),
        };
        let old_root = std::mem::replace(&mut self.root, placeholder);
        let new_id = self.alloc_id();
        let kind = match combinator {
            GroupCombinator::All => RuleDraftKind::All(vec![old_root]),
            GroupCombinator::Any => RuleDraftKind::Any(vec![old_root]),
            GroupCombinator::Not => RuleDraftKind::Not(Box::new(old_root)),
        };
        self.root = RuleDraftNode { id: new_id, kind };
    }

    fn alloc_id(&mut self) -> NodeId {
        let id = self.next_node_id;
        self.next_node_id = self.next_node_id.saturating_add(1);
        id
    }
}

fn rule_to_draft(rule: &PerspectiveRule, next_id: &mut NodeId) -> RuleDraftNode {
    let id = *next_id;
    *next_id = next_id.saturating_add(1);
    let today = Local::now().date_naive();
    let default_date = format_ymd(today);
    let default_end = format_ymd(today.checked_add_signed(Duration::days(7)).unwrap_or(today));

    let kind = match rule {
        PerspectiveRule::All(children) => {
            RuleDraftKind::All(children.iter().map(|c| rule_to_draft(c, next_id)).collect())
        }
        PerspectiveRule::Any(children) => {
            RuleDraftKind::Any(children.iter().map(|c| rule_to_draft(c, next_id)).collect())
        }
        PerspectiveRule::Not(child) => RuleDraftKind::Not(Box::new(rule_to_draft(child, next_id))),
        PerspectiveRule::Status(status) => RuleDraftKind::Status(*status),
        PerspectiveRule::Flagged(flagged) => RuleDraftKind::Flagged(*flagged),
        PerspectiveRule::Tags(condition) => match condition {
            TagCondition::AnyOf(ids) => RuleDraftKind::Tags {
                mode: TagMatchMode::AnyOf,
                tag_ids: ids.clone(),
            },
            TagCondition::AllOf(ids) => RuleDraftKind::Tags {
                mode: TagMatchMode::AllOf,
                tag_ids: ids.clone(),
            },
            TagCondition::NoneOf(ids) => RuleDraftKind::Tags {
                mode: TagMatchMode::NoneOf,
                tag_ids: ids.clone(),
            },
            TagCondition::Untagged => RuleDraftKind::Tags {
                mode: TagMatchMode::Untagged,
                tag_ids: Vec::new(),
            },
        },
        PerspectiveRule::Project(condition) => match condition {
            ProjectCondition::AnyOf(ids) => RuleDraftKind::Project {
                mode: ProjectMatchMode::AnyOf,
                project_ids: ids.clone(),
            },
            ProjectCondition::Inbox => RuleDraftKind::Project {
                mode: ProjectMatchMode::Inbox,
                project_ids: Vec::new(),
            },
        },
        PerspectiveRule::Estimate(condition) => match condition {
            EstimateCondition::AtMost(minutes) => RuleDraftKind::Estimate {
                mode: EstimateMatchMode::AtMost,
                minutes_text: minutes.to_string(),
                max_minutes_text: minutes.saturating_mul(2).max(30).to_string(),
            },
            EstimateCondition::AtLeast(minutes) => RuleDraftKind::Estimate {
                mode: EstimateMatchMode::AtLeast,
                minutes_text: minutes.to_string(),
                max_minutes_text: minutes.saturating_mul(2).max(60).to_string(),
            },
            EstimateCondition::Between { min, max } => RuleDraftKind::Estimate {
                mode: EstimateMatchMode::Between,
                minutes_text: min.to_string(),
                max_minutes_text: max.to_string(),
            },
            EstimateCondition::Missing => RuleDraftKind::Estimate {
                mode: EstimateMatchMode::Missing,
                minutes_text: "15".to_string(),
                max_minutes_text: "30".to_string(),
            },
        },
        PerspectiveRule::Date { field, condition } => {
            let (mode, days_text, date_text, end_date_text) = match condition {
                DateCondition::Exists => (
                    DateMatchMode::Exists,
                    "7".to_string(),
                    default_date,
                    default_end,
                ),
                DateCondition::Missing => (
                    DateMatchMode::Missing,
                    "7".to_string(),
                    default_date,
                    default_end,
                ),
                DateCondition::Today => (
                    DateMatchMode::Today,
                    "7".to_string(),
                    default_date,
                    default_end,
                ),
                DateCondition::Overdue => (
                    DateMatchMode::Overdue,
                    "7".to_string(),
                    default_date,
                    default_end,
                ),
                DateCondition::DueSoon => (
                    DateMatchMode::DueSoon,
                    "7".to_string(),
                    default_date,
                    default_end,
                ),
                DateCondition::NextDays(days) => (
                    DateMatchMode::NextDays,
                    days.to_string(),
                    default_date,
                    default_end,
                ),
                DateCondition::LastDays(days) => (
                    DateMatchMode::LastDays,
                    days.to_string(),
                    default_date,
                    default_end,
                ),
                DateCondition::Before(date) => (
                    DateMatchMode::Before,
                    "7".to_string(),
                    format_ymd(*date),
                    default_end,
                ),
                DateCondition::On(date) => (
                    DateMatchMode::On,
                    "7".to_string(),
                    format_ymd(*date),
                    default_end,
                ),
                DateCondition::After(date) => (
                    DateMatchMode::After,
                    "7".to_string(),
                    format_ymd(*date),
                    default_end,
                ),
                DateCondition::Between { start, end } => (
                    DateMatchMode::Between,
                    "7".to_string(),
                    format_ymd(*start),
                    format_ymd(*end),
                ),
            };
            RuleDraftKind::Date {
                field: *field,
                mode,
                days_text,
                date_text,
                end_date_text,
            }
        }
    };

    RuleDraftNode { id, kind }
}

fn add_child_to_node(
    node: &mut RuleDraftNode,
    parent_id: NodeId,
    new_child: RuleDraftNode,
    extra_wrapper_id: NodeId,
    parent_depth: usize,
    max_depth: usize,
) -> bool {
    if node.id == parent_id {
        match &mut node.kind {
            RuleDraftKind::All(children) | RuleDraftKind::Any(children) => {
                children.push(new_child);
                return true;
            }
            RuleDraftKind::Not(inner) => match &mut inner.kind {
                RuleDraftKind::All(children) | RuleDraftKind::Any(children) => {
                    children.push(new_child);
                    return true;
                }
                _ => {
                    if parent_depth + 1 >= max_depth {
                        return false;
                    }
                    let placeholder = RuleDraftNode {
                        id: 0,
                        kind: RuleDraftKind::Status(StatusCondition::Available),
                    };
                    let prev_child = std::mem::replace(inner.as_mut(), placeholder);
                    *inner.as_mut() = RuleDraftNode {
                        id: extra_wrapper_id,
                        kind: RuleDraftKind::All(vec![prev_child, new_child]),
                    };
                    return true;
                }
            },
            _ => return false,
        }
    }
    match &mut node.kind {
        RuleDraftKind::All(children) | RuleDraftKind::Any(children) => {
            for child in children {
                if add_child_to_node(
                    child,
                    parent_id,
                    new_child.clone(),
                    extra_wrapper_id,
                    parent_depth,
                    max_depth,
                ) {
                    return true;
                }
            }
            false
        }
        RuleDraftKind::Not(child) => add_child_to_node(
            child,
            parent_id,
            new_child,
            extra_wrapper_id,
            parent_depth,
            max_depth,
        ),
        _ => false,
    }
}

fn update_node_combinator(
    node: &mut RuleDraftNode,
    target_id: NodeId,
    combinator: GroupCombinator,
    fallback_leaf_id: NodeId,
    wrapper_id: NodeId,
) -> bool {
    if node.id == target_id {
        if node.kind.combinator() == Some(combinator) {
            return false;
        }
        let prev_kind = std::mem::replace(
            &mut node.kind,
            RuleDraftKind::Status(StatusCondition::Available),
        );
        node.kind = match (prev_kind, combinator) {
            (RuleDraftKind::All(children), GroupCombinator::Any) => RuleDraftKind::Any(children),
            (RuleDraftKind::Any(children), GroupCombinator::All) => RuleDraftKind::All(children),
            (RuleDraftKind::All(mut children), GroupCombinator::Not) => {
                let inner = match children.len() {
                    0 => RuleDraftNode {
                        id: fallback_leaf_id,
                        kind: RuleDraftKind::Status(StatusCondition::Available),
                    },
                    1 => children.remove(0),
                    _ => RuleDraftNode {
                        id: wrapper_id,
                        kind: RuleDraftKind::All(children),
                    },
                };
                RuleDraftKind::Not(Box::new(inner))
            }
            (RuleDraftKind::Any(mut children), GroupCombinator::Not) => {
                let inner = match children.len() {
                    0 => RuleDraftNode {
                        id: fallback_leaf_id,
                        kind: RuleDraftKind::Status(StatusCondition::Available),
                    },
                    1 => children.remove(0),
                    _ => RuleDraftNode {
                        id: wrapper_id,
                        kind: RuleDraftKind::Any(children),
                    },
                };
                RuleDraftKind::Not(Box::new(inner))
            }
            (RuleDraftKind::Not(child), GroupCombinator::All) => match child.kind {
                RuleDraftKind::All(grand) => RuleDraftKind::All(grand),
                _ => RuleDraftKind::All(vec![*child]),
            },
            (RuleDraftKind::Not(child), GroupCombinator::Any) => match child.kind {
                RuleDraftKind::Any(grand) => RuleDraftKind::Any(grand),
                _ => RuleDraftKind::Any(vec![*child]),
            },
            (other, _) => {
                node.kind = other;
                return false;
            }
        };
        return true;
    }

    match &mut node.kind {
        RuleDraftKind::All(children) | RuleDraftKind::Any(children) => {
            children.iter_mut().any(|c| {
                update_node_combinator(c, target_id, combinator, fallback_leaf_id, wrapper_id)
            })
        }
        RuleDraftKind::Not(child) => {
            update_node_combinator(child, target_id, combinator, fallback_leaf_id, wrapper_id)
        }
        _ => false,
    }
}

fn update_leaf_kind(node: &mut RuleDraftNode, target_id: NodeId, leaf_kind: LeafKind) -> bool {
    if node.id == target_id {
        if node.kind.leaf_kind() == Some(leaf_kind) || node.kind.leaf_kind().is_none() {
            return false;
        }
        node.kind = RuleDraftKind::default_for_leaf(leaf_kind);
        return true;
    }
    match &mut node.kind {
        RuleDraftKind::All(children) | RuleDraftKind::Any(children) => children
            .iter_mut()
            .any(|c| update_leaf_kind(c, target_id, leaf_kind)),
        RuleDraftKind::Not(child) => update_leaf_kind(child, target_id, leaf_kind),
        _ => false,
    }
}

fn remove_child_node(node: &mut RuleDraftNode, target_id: NodeId) -> bool {
    match &mut node.kind {
        RuleDraftKind::All(children) | RuleDraftKind::Any(children) => {
            if let Some(pos) = children.iter().position(|c| c.id == target_id) {
                children.remove(pos);
                return true;
            }
            children.iter_mut().any(|c| remove_child_node(c, target_id))
        }
        RuleDraftKind::Not(child) => remove_child_node(child, target_id),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// 5. Validation & Parsing Helpers
// ---------------------------------------------------------------------------

fn parse_non_negative_u32(raw: &str, label: &str) -> Result<u32, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{label}不能为空，请输入非负整数。"));
    }
    trimmed
        .parse::<u32>()
        .map_err(|_| format!("{label}「{trimmed}」格式无效，请输入非负整数。"))
}

fn parse_relative_days(raw: &str, label: &str) -> Result<u32, String> {
    let days = parse_non_negative_u32(raw, label)?;
    if days > MAX_PERSPECTIVE_RELATIVE_DAYS {
        return Err(format!(
            "{label}不能超过 {MAX_PERSPECTIVE_RELATIVE_DAYS} 天（当前输入：{days}）。"
        ));
    }
    Ok(days)
}

fn format_ymd(date: NaiveDate) -> String {
    format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day())
}

fn parse_strict_ymd(raw: &str, label: &str) -> Result<NaiveDate, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{label}不能为空，请按 YYYY-MM-DD 格式输入。"));
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return Err(format!(
            "{label}「{trimmed}」格式无效，请使用 YYYY-MM-DD（例如 2026-12-05）。"
        ));
    }
    let parse_slice = |range: std::ops::Range<usize>| -> Option<u32> {
        bytes[range].iter().try_fold(0u32, |acc, &b| {
            if b.is_ascii_digit() {
                Some(acc * 10 + u32::from(b - b'0'))
            } else {
                None
            }
        })
    };
    let Some(year_u32) = parse_slice(0..4) else {
        return Err(format!(
            "{label}「{trimmed}」年份无效，请使用 4 位数字年份。"
        ));
    };
    let Some(month) = parse_slice(5..7) else {
        return Err(format!("{label}「{trimmed}」月份无效。"));
    };
    let Some(day) = parse_slice(8..10) else {
        return Err(format!("{label}「{trimmed}」日期无效。"));
    };
    let year = i32::try_from(year_u32)
        .ok()
        .filter(|y| (0..=9999).contains(y))
        .ok_or_else(|| format!("{label}「{trimmed}」年份超出 0000–9999 范围。"))?;
    NaiveDate::from_ymd_opt(year, month, day)
        .ok_or_else(|| format!("{label}「{trimmed}」不是有效的公历日期。"))
}

fn short_uuid_tag(id: Uuid) -> String {
    let s = id.to_string();
    s.chars().take(8).collect()
}

// ---------------------------------------------------------------------------
// 6. Immediate-Mode Rendering (`render_perspective_editor_modal` & panel)
// ---------------------------------------------------------------------------

enum TreeMutation {
    AddLeaf {
        parent_id: NodeId,
        leaf_kind: LeafKind,
    },
    AddGroup {
        parent_id: NodeId,
        combinator: GroupCombinator,
    },
    SetCombinator {
        node_id: NodeId,
        combinator: GroupCombinator,
    },
    SetLeafKind {
        node_id: NodeId,
        leaf_kind: LeafKind,
    },
    RemoveNode {
        node_id: NodeId,
    },
    WrapRoot {
        combinator: GroupCombinator,
    },
}

/// Renders the custom perspective visual rule-tree & layout editor as a responsive centered modal
/// overlay above the current window.
///
/// Returns deferred [`PerspectiveEditorAction`] events (`Save`, `Delete`, `Cancel`,
/// `DraftChanged`). When `state.is_open` is `false`, returns immediately with zero widgets drawn.
pub fn render_perspective_editor_modal(
    ui: &mut Ui<'_>,
    state: &mut PerspectiveEditorState,
    ctx: &PerspectiveEditorContext<'_>,
) -> Vec<PerspectiveEditorAction> {
    if !state.is_open {
        return Vec::new();
    }

    let palette = Palette::from_theme(&ui.theme());
    let (win_w, win_h) = ui.window_size();
    let scrim = if palette.is_dark {
        Color::hex(0x000000).alpha(0.58)
    } else {
        Color::hex(0x0F172A).alpha(0.36)
    };

    // Full-window dimmed backdrop beneath the centered modal card.
    ui.overlay(Place::At(0.0, 0.0))
        .size(win_w.max(1.0), win_h.max(1.0))
        .bg(scrim)
        .children(|_| {});

    let modal_w = (win_w - 32.0).clamp(280.0, 740.0).min(win_w.max(280.0));
    let modal_h = (win_h - 32.0).clamp(320.0, 680.0).min(win_h.max(300.0));

    let mut actions = Vec::new();
    ui.overlay(Place::Center)
        .size(modal_w, modal_h)
        .min_w(0)
        .min_h(0)
        .bg(palette.inspector_bg)
        .border(1, palette.inspector_border)
        .rounded(12)
        .shadow(
            32,
            12,
            Color::hex(0x000000).alpha(if palette.is_dark { 0.55 } else { 0.22 }),
        )
        .overflow_hidden()
        .children(|ui| {
            actions = render_perspective_editor_panel_with_palette(ui, &palette, state, ctx);
        });

    // Escape closes delete confirmation first, otherwise cancels and closes the modal.
    if ui.key_pressed(Key::Escape) {
        if state.confirming_delete {
            state.cancel_delete_confirm();
        } else {
            state.close();
            actions.push(PerspectiveEditorAction::Cancel);
        }
    }

    actions
}

/// Renders the perspective editor interior directly inside the caller's container (e.g. a side
/// sheet, drawer, or embedded layout) without a full-window scrim overlay.
pub fn render_perspective_editor_panel(
    ui: &mut Ui<'_>,
    state: &mut PerspectiveEditorState,
    ctx: &PerspectiveEditorContext<'_>,
) -> Vec<PerspectiveEditorAction> {
    if !state.is_open {
        return Vec::new();
    }
    let palette = Palette::from_theme(&ui.theme());
    let mut actions = render_perspective_editor_panel_with_palette(ui, &palette, state, ctx);
    if ui.key_pressed(Key::Escape) {
        if state.confirming_delete {
            state.cancel_delete_confirm();
        } else {
            state.close();
            actions.push(PerspectiveEditorAction::Cancel);
        }
    }
    actions
}

fn render_perspective_editor_panel_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut PerspectiveEditorState,
    ctx: &PerspectiveEditorContext<'_>,
) -> Vec<PerspectiveEditorAction> {
    let mut actions = Vec::new();
    let mut draft_changed = false;
    let accent = if palette.is_dark {
        Color::hex(0x53A8FF)
    } else {
        COLOR_PROJECTS
    };
    let live_rule_valid = state.try_build_spec().is_ok();

    ui.column().fill().min_w(0).min_h(0).children(|ui| {
        // -------------------------------------------------------------------
        // Top Header: Modal title + Live Match Preview Badge + Close button + Name input
        // -------------------------------------------------------------------
        ui.column()
            .w_fill()
            .min_w(0)
            .px(16)
            .py(12)
            .gap(10)
            .bg(palette.inspector_card_bg)
            .children(|ui| {
                // Header title row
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
                            .gap(7)
                            .items_center()
                            .children(|ui| {
                                ui.icon(IconName::Filter).size(16).text_color(accent);
                                let heading = if state.is_editing() {
                                    "编辑自定义透视"
                                } else {
                                    "新建自定义透视"
                                };
                                ui.text(heading)
                                    .w_fill()
                                    .text_size(15)
                                    .font_semibold()
                                    .text_color(palette.text_primary)
                                    .truncate();
                            });

                        // Right-aligned live preview badge + close button (never shrink away)
                        ui.row()
                            .gap(8)
                            .items_center()
                            .layout_priority(1.0)
                            .children(|ui| {
                                render_preview_count_badge(
                                    ui,
                                    palette,
                                    accent,
                                    ctx.preview_match_count,
                                    live_rule_valid,
                                );
                                if compact_icon_button(
                                    ui,
                                    palette,
                                    IconName::Close,
                                    "关闭透视编辑器",
                                    "关闭 (Esc)",
                                    false,
                                    false,
                                ) {
                                    state.close();
                                    actions.push(PerspectiveEditorAction::Cancel);
                                }
                            });
                    });

                // Perspective title input row
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .gap(8)
                    .items_center()
                    .children(|ui| {
                        ui.text("透视名称")
                            .text_size(12)
                            .font_medium()
                            .text_color(palette.text_secondary);
                        let resp = ui
                            .text_input(&mut state.title)
                            .w_fill()
                            .placeholder("输入透视名称，例如：深度工作 / 本周冲刺")
                            .aria_label("透视名称")
                            .response();
                        if resp.changed() {
                            state.validation_error = None;
                            draft_changed = true;
                        }
                    });

                // Preset template bar (in Create mode)
                if !state.is_editing() {
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .gap(6)
                        .items_start()
                        .children(|ui| {
                            ui.text("预设模板")
                                .text_size(11)
                                .text_color(palette.text_muted);
                            ui.flow().w_fill().min_w(0).gap(5).children(|ui| {
                                for preset in PerspectivePreset::ALL {
                                    if pill_button(
                                        ui,
                                        palette,
                                        preset.label(),
                                        &format!("应用预设模板：{}", preset.label()),
                                        false,
                                        accent,
                                    ) {
                                        state.apply_preset(preset);
                                        draft_changed = true;
                                    }
                                }
                            });
                        });
                }
            });

        ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

        // -------------------------------------------------------------------
        // Middle Scrollable Body: Visual Rule Tree + Grouping & Sorting Config
        // -------------------------------------------------------------------
        let mut pending_mutation: Option<TreeMutation> = None;

        ui.scroll().fill().min_w(0).min_h(0).children(|ui| {
            ui.column().w_fill().min_w(0).p(14).gap(12).children(|ui| {
                // Section 1: Visual Rule Tree
                ui.column().w_fill().min_w(0).gap(8).children(|ui| {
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
                                    ui.icon(IconName::ListTree).size(14).text_color(accent);
                                    ui.text("筛选规则树")
                                        .w_fill()
                                        .text_size(13)
                                        .font_semibold()
                                        .text_color(palette.text_primary)
                                        .truncate();
                                });
                            ui.text(format!(
                                "当前深度 {}/{}",
                                state.max_depth(),
                                MAX_EDITOR_NESTING_DEPTH
                            ))
                            .text_size(11)
                            .text_color(palette.text_muted);
                        });

                    if render_rule_node(
                        ui,
                        palette,
                        &mut state.root,
                        1,
                        true,
                        false,
                        ctx,
                        &mut pending_mutation,
                    ) {
                        state.validation_error = None;
                        draft_changed = true;
                    }
                });

                // Section 2: Grouping & Sorting Layout Configuration Card
                if render_layout_config_card(
                    ui,
                    palette,
                    accent,
                    &mut state.group_by,
                    &mut state.sort_by,
                    &mut state.sort_order,
                ) {
                    state.validation_error = None;
                    draft_changed = true;
                }
            });
        });

        if let Some(mutation) = pending_mutation {
            let applied = match mutation {
                TreeMutation::AddLeaf {
                    parent_id,
                    leaf_kind,
                } => state.add_leaf_to_group(parent_id, leaf_kind).is_some(),
                TreeMutation::AddGroup {
                    parent_id,
                    combinator,
                } => state.add_nested_group(parent_id, combinator).is_some(),
                TreeMutation::SetCombinator {
                    node_id,
                    combinator,
                } => state.set_group_combinator(node_id, combinator),
                TreeMutation::SetLeafKind { node_id, leaf_kind } => {
                    state.set_leaf_kind(node_id, leaf_kind)
                }
                TreeMutation::RemoveNode { node_id } => state.remove_node(node_id),
                TreeMutation::WrapRoot { combinator } => {
                    state.wrap_root_in_group(combinator);
                    true
                }
            };
            if applied {
                state.validation_error = None;
                draft_changed = true;
            }
        }

        // -------------------------------------------------------------------
        // Validation Error Banner (shown when save is blocked or input invalid)
        // -------------------------------------------------------------------
        if let Some(err) = state.validation_error.as_deref() {
            ui.row()
                .w_fill()
                .min_w(0)
                .px(16)
                .py(8)
                .gap(8)
                .items_center()
                .bg(palette
                    .overdue
                    .alpha(if palette.is_dark { 0.18 } else { 0.10 }))
                .border(1, palette.overdue.alpha(0.45))
                .children(|ui| {
                    ui.icon(IconName::Alert)
                        .size(14)
                        .text_color(palette.overdue);
                    ui.text(err)
                        .w_fill()
                        .text_size(12)
                        .font_medium()
                        .text_color(palette.overdue);
                });
        }

        ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

        // -------------------------------------------------------------------
        // Bottom Footer Bar: Delete (with 2-step confirm) | Cancel & Save
        // -------------------------------------------------------------------
        ui.row()
            .w_fill()
            .min_w(0)
            .px(16)
            .py(10)
            .gap(8)
            .flex_wrap()
            .justify_between()
            .items_center()
            .bg(palette.inspector_card_bg)
            .children(|ui| {
                // Left side: Delete flow in Edit mode
                ui.row().gap(6).items_center().flex_wrap().children(|ui| {
                    if state.is_editing() {
                        if state.confirming_delete {
                            ui.text("确定删除此透视？")
                                .text_size(12)
                                .font_semibold()
                                .text_color(palette.overdue);
                            if ui
                                .button("确认删除")
                                .danger()
                                .small()
                                .aria_label("确认删除透视")
                                .clicked()
                                && let Some(id) = state.confirm_delete()
                            {
                                state.close();
                                actions.push(PerspectiveEditorAction::Delete(id));
                            }
                            if ui
                                .button("取消删除")
                                .outline()
                                .small()
                                .aria_label("取消删除透视")
                                .clicked()
                            {
                                state.cancel_delete_confirm();
                            }
                        } else if ui
                            .button("删除透视")
                            .outline()
                            .small()
                            .icon(IconName::Trash)
                            .aria_label("删除透视")
                            .clicked()
                        {
                            state.begin_delete_confirm();
                        }
                    }
                });

                // Right side: Cancel + Primary Save
                ui.row()
                    .gap(8)
                    .items_center()
                    .layout_priority(1.0)
                    .children(|ui| {
                        if ui
                            .button("取消")
                            .outline()
                            .small()
                            .aria_label("取消编辑透视")
                            .clicked()
                        {
                            state.close();
                            actions.push(PerspectiveEditorAction::Cancel);
                        }
                        if ui
                            .button("保存透视")
                            .primary()
                            .small()
                            .icon(IconName::Check)
                            .aria_label("保存透视")
                            .clicked()
                        {
                            match state.to_validated_payload() {
                                Ok(payload) => {
                                    state.validation_error = None;
                                    actions.push(PerspectiveEditorAction::Save(payload));
                                }
                                Err(err) => {
                                    state.validation_error = Some(err);
                                }
                            }
                        }
                    });
            });
    });

    if draft_changed {
        actions.push(PerspectiveEditorAction::DraftChanged);
    }
    actions
}

fn render_preview_count_badge(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    count: usize,
    rule_valid: bool,
) {
    let (label, fg, bg, border) = if rule_valid {
        (
            format!("当前匹配 {count} 项动作"),
            accent,
            accent.alpha(if palette.is_dark { 0.18 } else { 0.11 }),
            accent.alpha(0.35),
        )
    } else {
        (
            "规则待修正".to_string(),
            palette.overdue,
            palette
                .overdue
                .alpha(if palette.is_dark { 0.18 } else { 0.10 }),
            palette.overdue.alpha(0.4),
        )
    };
    ui.row()
        .px(9)
        .py(3)
        .gap(5)
        .items_center()
        .bg(bg)
        .border(1, border)
        .rounded(999)
        .children(|ui| {
            ui.icon(if rule_valid {
                IconName::Eye
            } else {
                IconName::Alert
            })
            .size(12)
            .text_color(fg);
            ui.text(&label).text_size(11).font_semibold().text_color(fg);
        });
}

// ---------------------------------------------------------------------------
// 7. Recursive Rule Tree Renderer
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn render_rule_node(
    ui: &mut Ui<'_>,
    palette: &Palette,
    node: &mut RuleDraftNode,
    depth: usize,
    is_root: bool,
    locked_single_child: bool,
    ctx: &PerspectiveEditorContext<'_>,
    mutation: &mut Option<TreeMutation>,
) -> bool {
    let node_id = node.id;
    ui.key(node_id, |ui| match node.kind.combinator() {
        Some(combinator) => render_group_node(
            ui,
            palette,
            node,
            combinator,
            depth,
            is_root,
            locked_single_child,
            ctx,
            mutation,
        ),
        None => render_leaf_node(
            ui,
            palette,
            node,
            is_root,
            locked_single_child,
            ctx,
            mutation,
        ),
    })
}

#[allow(clippy::too_many_arguments)]
fn render_group_node(
    ui: &mut Ui<'_>,
    palette: &Palette,
    node: &mut RuleDraftNode,
    combinator: GroupCombinator,
    depth: usize,
    is_root: bool,
    locked_single_child: bool,
    ctx: &PerspectiveEditorContext<'_>,
    mutation: &mut Option<TreeMutation>,
) -> bool {
    let mut changed = false;
    let node_id = node.id;
    let group_accent = match combinator {
        GroupCombinator::All => {
            if palette.is_dark {
                Color::hex(0x53A8FF)
            } else {
                COLOR_PROJECTS
            }
        }
        GroupCombinator::Any => {
            if palette.is_dark {
                Color::hex(0x9E77ED)
            } else {
                COLOR_TAGS
            }
        }
        GroupCombinator::Not => {
            if palette.is_dark {
                Color::hex(0xF97066)
            } else {
                COLOR_FORECAST
            }
        }
    };
    let card_bg = if depth.is_multiple_of(2) {
        palette
            .inspector_pill_bg
            .alpha(if palette.is_dark { 0.55 } else { 0.52 })
    } else {
        palette.inspector_card_bg
    };
    let can_add_nested_group = depth < MAX_EDITOR_NESTING_DEPTH;
    let child_count = match &node.kind {
        RuleDraftKind::All(c) | RuleDraftKind::Any(c) => c.len(),
        RuleDraftKind::Not(_) => 1,
        _ => 0,
    };

    ui.column()
        .w_fill()
        .min_w(0)
        .p(10)
        .gap(8)
        .bg(card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            // Group header bar
            ui.row()
                .w_fill()
                .min_w(0)
                .flex_wrap()
                .justify_between()
                .items_center()
                .gap(6)
                .children(|ui| {
                    // Combinator segmented toggle + child summary
                    ui.row().gap(6).items_center().flex_wrap().children(|ui| {
                        ui.container(
                            Style::default()
                                .w(3)
                                .h(18)
                                .bg(group_accent)
                                .rounded(2),
                        );
                        if let Some(next_comb) = combinator_segmented_control(
                            ui,
                            palette,
                            node_id,
                            combinator,
                            group_accent,
                        ) && next_comb != combinator
                        {
                            *mutation = Some(TreeMutation::SetCombinator {
                                node_id,
                                combinator: next_comb,
                            });
                        }
                        ui.text(format!("{child_count} 项"))
                            .text_size(11)
                            .text_color(palette.text_muted);
                    });

                    // Group action controls: + Add Condition, + Add Nested Group, Delete Group
                    ui.row().gap(5).items_center().flex_wrap().children(|ui| {
                        if small_action_chip(
                            ui,
                            palette,
                            IconName::Plus,
                            "添加条件",
                            &format!("条件组 #{node_id} 添加条件"),
                            "在此条件组内添加一条新的筛选条件",
                            false,
                            group_accent,
                        ) {
                            *mutation = Some(TreeMutation::AddLeaf {
                                parent_id: node_id,
                                leaf_kind: LeafKind::Status,
                            });
                        }

                        let group_tip = if can_add_nested_group {
                            "在此条件组内添加一个嵌套条件组"
                        } else {
                            "已达到编辑器最大嵌套深度（5 层）"
                        };
                        if small_action_chip(
                            ui,
                            palette,
                            IconName::Layers,
                            "嵌套组",
                            &format!("条件组 #{node_id} 添加嵌套条件组"),
                            group_tip,
                            !can_add_nested_group,
                            group_accent,
                        ) {
                            *mutation = Some(TreeMutation::AddGroup {
                                parent_id: node_id,
                                combinator: GroupCombinator::Any,
                            });
                        }

                        if !is_root
                            && !locked_single_child
                            && compact_icon_button(
                                ui,
                                palette,
                                IconName::Trash,
                                &format!("删除条件组 #{node_id}"),
                                "删除此嵌套条件组",
                                false,
                                true,
                            )
                        {
                            *mutation = Some(TreeMutation::RemoveNode { node_id });
                        }
                    });
                });

            // Indented child branch container with left vertical guide line
            let visual_indent = if depth <= MAX_EDITOR_NESTING_DEPTH {
                8
            } else {
                4
            };
            ui.row()
                .w_fill()
                .min_w(0)
                .pl(visual_indent)
                .gap(8)
                .items_stretch()
                .children(|ui| {
                    // Left vertical guide line
                    ui.container(
                        Style::default()
                            .w(2)
                            .h_fill()
                            .min_h(16)
                            .bg(group_accent.alpha(if palette.is_dark { 0.48 } else { 0.35 }))
                            .rounded(1),
                    );

                    ui.column().w_fill().min_w(0).gap(7).children(|ui| match &mut node.kind {
                        RuleDraftKind::All(children) | RuleDraftKind::Any(children) => {
                            if children.is_empty() {
                                ui.row()
                                    .w_fill()
                                    .min_w(0)
                                    .px(10)
                                    .py(8)
                                    .gap(6)
                                    .items_center()
                                    .bg(palette.overdue.alpha(0.08))
                                    .border(1, palette.overdue.alpha(0.32))
                                    .rounded(6)
                                    .children(|ui| {
                                        ui.icon(IconName::Alert)
                                            .size(13)
                                            .text_color(palette.overdue);
                                        ui.text(
                                            "此条件组为空，请点击「添加条件」补充筛选规则，或删除该空组。",
                                        )
                                        .w_fill()
                                        .text_size(11)
                                        .text_color(palette.overdue);
                                    });
                            } else {
                                for child in children.iter_mut() {
                                    if render_rule_node(
                                        ui,
                                        palette,
                                        child,
                                        depth + 1,
                                        false,
                                        false,
                                        ctx,
                                        mutation,
                                    ) {
                                        changed = true;
                                    }
                                }
                            }
                        }
                        RuleDraftKind::Not(child) => {
                            if render_rule_node(
                                ui,
                                palette,
                                child,
                                depth + 1,
                                false,
                                true,
                                ctx,
                                mutation,
                            ) {
                                changed = true;
                            }
                        }
                        _ => {}
                    });
                });
        });

    changed
}

fn render_leaf_node(
    ui: &mut Ui<'_>,
    palette: &Palette,
    node: &mut RuleDraftNode,
    is_root: bool,
    locked_single_child: bool,
    ctx: &PerspectiveEditorContext<'_>,
    mutation: &mut Option<TreeMutation>,
) -> bool {
    let mut changed = false;
    let node_id = node.id;
    let Some(leaf_kind) = node.kind.leaf_kind() else {
        return false;
    };
    let leaf_accent = leaf_accent_color(palette, leaf_kind);

    ui.column()
        .w_fill()
        .min_w(0)
        .p(9)
        .gap(7)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(7)
        .children(|ui| {
            // Top bar of leaf card: Leaf kind selector pills + Delete / Wrap-root button
            ui.row()
                .w_fill()
                .min_w(0)
                .flex_wrap()
                .justify_between()
                .items_center()
                .gap(6)
                .children(|ui| {
                    ui.flow().w_fill().min_w(0).gap(4).children(|ui| {
                        for candidate in LeafKind::ALL {
                            let selected = candidate == leaf_kind;
                            if pill_button(
                                ui,
                                palette,
                                candidate.label(),
                                &format!("条件 #{node_id} 类型：{}", candidate.label()),
                                selected,
                                leaf_accent_color(palette, candidate),
                            ) && !selected
                            {
                                *mutation = Some(TreeMutation::SetLeafKind {
                                    node_id,
                                    leaf_kind: candidate,
                                });
                            }
                        }
                    });

                    ui.row()
                        .gap(4)
                        .items_center()
                        .layout_priority(1.0)
                        .children(|ui| {
                            if is_root
                                && small_action_chip(
                                    ui,
                                    palette,
                                    IconName::Layers,
                                    "转为条件组",
                                    "将根条件升级为条件组",
                                    "将此单条规则包装为条件组以添加更多条件",
                                    false,
                                    leaf_accent,
                                )
                            {
                                *mutation = Some(TreeMutation::WrapRoot {
                                    combinator: GroupCombinator::All,
                                });
                            }
                            if !is_root
                                && !locked_single_child
                                && compact_icon_button(
                                    ui,
                                    palette,
                                    IconName::Trash,
                                    &format!("删除条件 #{node_id}"),
                                    "删除此筛选条件",
                                    false,
                                    true,
                                )
                            {
                                *mutation = Some(TreeMutation::RemoveNode { node_id });
                            }
                        });
                });

            // Leaf-specific value editor
            match &mut node.kind {
                RuleDraftKind::Status(status) => {
                    ui.flow().w_fill().min_w(0).gap(5).children(|ui| {
                        for &candidate in StatusCondition::ALL {
                            let selected = *status == candidate;
                            if pill_button(
                                ui,
                                palette,
                                candidate.label_zh(),
                                &format!("条件 #{node_id} 状态：{}", candidate.label_zh()),
                                selected,
                                leaf_accent,
                            ) && !selected
                            {
                                *status = candidate;
                                changed = true;
                            }
                        }
                    });
                }

                RuleDraftKind::Flagged(flagged) => {
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .gap(6)
                        .items_center()
                        .children(|ui| {
                            for (val, label) in [(true, "已标旗"), (false, "未标旗")] {
                                let selected = *flagged == val;
                                if pill_button(
                                    ui,
                                    palette,
                                    label,
                                    &format!("条件 #{node_id} 旗标：{label}"),
                                    selected,
                                    leaf_accent,
                                ) && !selected
                                {
                                    *flagged = val;
                                    changed = true;
                                }
                            }
                            ui.text("（包含从项目或父任务继承的旗标）")
                                .text_size(11)
                                .text_color(palette.text_muted);
                        });
                }

                RuleDraftKind::Tags { mode, tag_ids } => {
                    ui.column().w_fill().min_w(0).gap(6).children(|ui| {
                        ui.flow().w_fill().min_w(0).gap(4).children(|ui| {
                            for candidate in TagMatchMode::ALL {
                                let selected = *mode == candidate;
                                if pill_button(
                                    ui,
                                    palette,
                                    candidate.label(),
                                    &format!("条件 #{node_id} 标签模式：{}", candidate.label()),
                                    selected,
                                    leaf_accent,
                                ) && !selected
                                {
                                    *mode = candidate;
                                    changed = true;
                                }
                            }
                        });

                        if *mode != TagMatchMode::Untagged {
                            if render_uuid_capsule_picker(
                                ui,
                                palette,
                                node_id,
                                "标签",
                                ctx.available_tags,
                                tag_ids,
                                leaf_accent,
                            ) {
                                changed = true;
                            }
                            if tag_ids.is_empty() {
                                let hint = match mode {
                                    TagMatchMode::AnyOf => "未选择标签：当前规则不会匹配任何任务。",
                                    TagMatchMode::AllOf | TagMatchMode::NoneOf => {
                                        "未选择标签：请点选上方标签胶囊以限定范围。"
                                    }
                                    TagMatchMode::Untagged => "",
                                };
                                ui.text(hint)
                                    .w_fill()
                                    .text_size(11)
                                    .text_color(palette.text_muted);
                            }
                        }
                    });
                }

                RuleDraftKind::Project { mode, project_ids } => {
                    ui.column().w_fill().min_w(0).gap(6).children(|ui| {
                        ui.flow().w_fill().min_w(0).gap(4).children(|ui| {
                            for candidate in ProjectMatchMode::ALL {
                                let selected = *mode == candidate;
                                if pill_button(
                                    ui,
                                    palette,
                                    candidate.label(),
                                    &format!("条件 #{node_id} 项目模式：{}", candidate.label()),
                                    selected,
                                    leaf_accent,
                                ) && !selected
                                {
                                    *mode = candidate;
                                    changed = true;
                                }
                            }
                        });

                        if *mode == ProjectMatchMode::AnyOf {
                            if render_uuid_capsule_picker(
                                ui,
                                palette,
                                node_id,
                                "项目",
                                ctx.available_projects,
                                project_ids,
                                leaf_accent,
                            ) {
                                changed = true;
                            }
                            if project_ids.is_empty() {
                                ui.text("未选择项目：当前规则不会匹配任何任务。")
                                    .w_fill()
                                    .text_size(11)
                                    .text_color(palette.text_muted);
                            }
                        }
                    });
                }

                RuleDraftKind::Estimate {
                    mode,
                    minutes_text,
                    max_minutes_text,
                } => {
                    ui.column().w_fill().min_w(0).gap(6).children(|ui| {
                        ui.flow().w_fill().min_w(0).gap(4).children(|ui| {
                            for candidate in EstimateMatchMode::ALL {
                                let selected = *mode == candidate;
                                if pill_button(
                                    ui,
                                    palette,
                                    candidate.label(),
                                    &format!("条件 #{node_id} 时长模式：{}", candidate.label()),
                                    selected,
                                    leaf_accent,
                                ) && !selected
                                {
                                    *mode = candidate;
                                    changed = true;
                                }
                            }
                        });

                        match mode {
                            EstimateMatchMode::AtMost | EstimateMatchMode::AtLeast => {
                                ui.row()
                                    .w_fill()
                                    .min_w(0)
                                    .flex_wrap()
                                    .gap(6)
                                    .items_center()
                                    .children(|ui| {
                                        let resp = ui
                                            .text_input(minutes_text)
                                            .small()
                                            .w(72)
                                            .placeholder("15")
                                            .aria_label(format!("条件 #{node_id} 预计时长分钟数"))
                                            .response();
                                        if resp.changed() {
                                            changed = true;
                                        }
                                        ui.text("分钟")
                                            .text_size(12)
                                            .text_color(palette.text_secondary);

                                        for preset in ESTIMATE_QUICK_PRESETS {
                                            let active = minutes_text.trim().parse::<u32>().ok()
                                                == Some(preset);
                                            if pill_button(
                                                ui,
                                                palette,
                                                &format!("{preset}m"),
                                                &format!("条件 #{node_id} 预计时长快捷：{preset}m"),
                                                active,
                                                leaf_accent,
                                            ) {
                                                *minutes_text = preset.to_string();
                                                changed = true;
                                            }
                                        }
                                    });
                            }
                            EstimateMatchMode::Between => {
                                ui.row()
                                    .w_fill()
                                    .min_w(0)
                                    .flex_wrap()
                                    .gap(6)
                                    .items_center()
                                    .children(|ui| {
                                        let min_resp = ui
                                            .text_input(minutes_text)
                                            .small()
                                            .w(68)
                                            .placeholder("5")
                                            .aria_label(format!("条件 #{node_id} 预计时长下限"))
                                            .response();
                                        if min_resp.changed() {
                                            changed = true;
                                        }
                                        ui.text("至")
                                            .text_size(12)
                                            .text_color(palette.text_secondary);
                                        let max_resp = ui
                                            .text_input(max_minutes_text)
                                            .small()
                                            .w(68)
                                            .placeholder("30")
                                            .aria_label(format!("条件 #{node_id} 预计时长上限"))
                                            .response();
                                        if max_resp.changed() {
                                            changed = true;
                                        }
                                        ui.text("分钟")
                                            .text_size(12)
                                            .text_color(palette.text_secondary);

                                        for (lo, hi) in [(5u32, 15u32), (15, 30), (30, 60)] {
                                            let active = minutes_text.trim().parse::<u32>().ok()
                                                == Some(lo)
                                                && max_minutes_text.trim().parse::<u32>().ok()
                                                    == Some(hi);
                                            if pill_button(
                                                ui,
                                                palette,
                                                &format!("{lo}–{hi}m"),
                                                &format!(
                                                    "条件 #{node_id} 预计时长区间：{lo}–{hi}m"
                                                ),
                                                active,
                                                leaf_accent,
                                            ) {
                                                *minutes_text = lo.to_string();
                                                *max_minutes_text = hi.to_string();
                                                changed = true;
                                            }
                                        }
                                    });
                            }
                            EstimateMatchMode::Missing => {
                                ui.text("匹配尚未设置预计时长的动作。")
                                    .w_fill()
                                    .text_size(11)
                                    .text_color(palette.text_muted);
                            }
                        }
                    });
                }

                RuleDraftKind::Date {
                    field,
                    mode,
                    days_text,
                    date_text,
                    end_date_text,
                } => {
                    ui.column().w_fill().min_w(0).gap(6).children(|ui| {
                        // Row 1: Date field selector (all 5 fields)
                        ui.flow().w_fill().min_w(0).gap(4).children(|ui| {
                            for &candidate_field in TaskDateField::ALL {
                                let selected = *field == candidate_field;
                                if pill_button(
                                    ui,
                                    palette,
                                    candidate_field.label_zh(),
                                    &format!(
                                        "条件 #{node_id} 日期字段：{}",
                                        candidate_field.label_zh()
                                    ),
                                    selected,
                                    leaf_accent,
                                ) && !selected
                                {
                                    *field = candidate_field;
                                    if *field != TaskDateField::Due && mode.requires_due_field() {
                                        *mode = DateMatchMode::Today;
                                    }
                                    changed = true;
                                }
                            }
                        });

                        // Row 2: Comparator selector (valid options for the chosen field)
                        ui.flow().w_fill().min_w(0).gap(4).children(|ui| {
                            for &candidate_mode in DateMatchMode::options_for(*field) {
                                let selected = *mode == candidate_mode;
                                if pill_button(
                                    ui,
                                    palette,
                                    candidate_mode.label(),
                                    &format!(
                                        "条件 #{node_id} 日期比较：{}",
                                        candidate_mode.label()
                                    ),
                                    selected,
                                    leaf_accent,
                                ) && !selected
                                {
                                    *mode = candidate_mode;
                                    changed = true;
                                }
                            }
                        });

                        // Row 3: Parameter inputs for relative days or absolute YYYY-MM-DD dates
                        match mode {
                            DateMatchMode::NextDays | DateMatchMode::LastDays => {
                                ui.row()
                                    .w_fill()
                                    .min_w(0)
                                    .flex_wrap()
                                    .gap(6)
                                    .items_center()
                                    .children(|ui| {
                                        let prefix = if *mode == DateMatchMode::NextDays {
                                            "未来"
                                        } else {
                                            "过去"
                                        };
                                        ui.text(prefix)
                                            .text_size(12)
                                            .text_color(palette.text_secondary);
                                        let resp = ui
                                            .text_input(days_text)
                                            .small()
                                            .w(68)
                                            .placeholder("7")
                                            .aria_label(format!("条件 #{node_id} 相对天数"))
                                            .response();
                                        if resp.changed() {
                                            changed = true;
                                        }
                                        ui.text("天内")
                                            .text_size(12)
                                            .text_color(palette.text_secondary);

                                        for preset in RELATIVE_DAYS_QUICK_PRESETS {
                                            let active = days_text.trim().parse::<u32>().ok()
                                                == Some(preset);
                                            if pill_button(
                                                ui,
                                                palette,
                                                &format!("{preset} 天"),
                                                &format!(
                                                    "条件 #{node_id} 相对天数快捷：{preset} 天"
                                                ),
                                                active,
                                                leaf_accent,
                                            ) {
                                                *days_text = preset.to_string();
                                                changed = true;
                                            }
                                        }
                                    });
                            }
                            DateMatchMode::Before | DateMatchMode::On | DateMatchMode::After => {
                                ui.row()
                                    .w_fill()
                                    .min_w(0)
                                    .flex_wrap()
                                    .gap(6)
                                    .items_center()
                                    .children(|ui| {
                                        let resp = ui
                                            .text_input(date_text)
                                            .small()
                                            .w(128)
                                            .placeholder("YYYY-MM-DD")
                                            .aria_label(format!("条件 #{node_id} 绝对日期"))
                                            .response();
                                        if resp.changed() {
                                            changed = true;
                                        }
                                        ui.text("格式：YYYY-MM-DD")
                                            .text_size(11)
                                            .text_color(palette.text_muted);
                                    });
                            }
                            DateMatchMode::Between => {
                                ui.row()
                                    .w_fill()
                                    .min_w(0)
                                    .flex_wrap()
                                    .gap(6)
                                    .items_center()
                                    .children(|ui| {
                                        let start_resp = ui
                                            .text_input(date_text)
                                            .small()
                                            .w(124)
                                            .placeholder("YYYY-MM-DD")
                                            .aria_label(format!("条件 #{node_id} 起始日期"))
                                            .response();
                                        if start_resp.changed() {
                                            changed = true;
                                        }
                                        ui.text("至")
                                            .text_size(12)
                                            .text_color(palette.text_secondary);
                                        let end_resp = ui
                                            .text_input(end_date_text)
                                            .small()
                                            .w(124)
                                            .placeholder("YYYY-MM-DD")
                                            .aria_label(format!("条件 #{node_id} 结束日期"))
                                            .response();
                                        if end_resp.changed() {
                                            changed = true;
                                        }
                                    });
                            }
                            DateMatchMode::Exists
                            | DateMatchMode::Missing
                            | DateMatchMode::Today
                            | DateMatchMode::Overdue
                            | DateMatchMode::DueSoon => {}
                        }
                    });
                }

                RuleDraftKind::All(_) | RuleDraftKind::Any(_) | RuleDraftKind::Not(_) => {}
            }
        });

    changed
}

fn render_uuid_capsule_picker(
    ui: &mut Ui<'_>,
    palette: &Palette,
    node_id: NodeId,
    noun: &str,
    available: &[(Uuid, String)],
    selected_ids: &mut Vec<Uuid>,
    accent: Color,
) -> bool {
    let mut changed = false;
    let unknown_ids: Vec<Uuid> = selected_ids
        .iter()
        .copied()
        .filter(|id| !available.iter().any(|(avail_id, _)| avail_id == id))
        .collect();

    if available.is_empty() && unknown_ids.is_empty() {
        ui.text(format!("当前工作区暂无可用{noun}。"))
            .w_fill()
            .text_size(11)
            .text_color(palette.text_muted);
        return false;
    }

    ui.flow().w_fill().min_w(0).gap(5).children(|ui| {
        for (id, title) in available {
            let is_selected = selected_ids.contains(id);
            let display_label = if is_selected {
                format!("✓ {title}")
            } else {
                title.clone()
            };
            if pill_button(
                ui,
                palette,
                &display_label,
                &format!("条件 #{node_id} {noun}：{title}"),
                is_selected,
                accent,
            ) {
                if let Some(pos) = selected_ids.iter().position(|x| x == id) {
                    selected_ids.remove(pos);
                } else {
                    selected_ids.push(*id);
                }
                changed = true;
            }
        }

        // Preserve & gracefully display deleted or unknown referenced IDs without silent loss.
        for orphan_id in unknown_ids {
            let short = short_uuid_tag(orphan_id);
            let label = format!("已删除{noun} ({short}) ×");
            if pill_button(
                ui,
                palette,
                &label,
                &format!("条件 #{node_id} 移除已删除{noun}：{short}"),
                true,
                palette.text_muted,
            ) {
                selected_ids.retain(|x| *x != orphan_id);
                changed = true;
            }
        }
    });

    changed
}

// ---------------------------------------------------------------------------
// 8. Grouping & Sorting Configuration Card
// ---------------------------------------------------------------------------

fn render_layout_config_card(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    group_by: &mut PerspectiveGroupBy,
    sort_by: &mut PerspectiveSortBy,
    sort_order: &mut SortOrder,
) -> bool {
    let mut changed = false;

    ui.column()
        .w_fill()
        .min_w(0)
        .p(12)
        .gap(10)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            // Section heading
            ui.row()
                .w_fill()
                .min_w(0)
                .gap(6)
                .items_center()
                .children(|ui| {
                    ui.icon(IconName::List).size(14).text_color(accent);
                    ui.text("分组与排序布局")
                        .w_fill()
                        .text_size(13)
                        .font_semibold()
                        .text_color(palette.text_primary)
                        .truncate();
                });

            // Group By picker
            ui.column().w_fill().min_w(0).gap(5).children(|ui| {
                ui.text("分组方式")
                    .text_size(12)
                    .font_medium()
                    .text_color(palette.text_secondary);
                ui.flow().w_fill().min_w(0).gap(5).children(|ui| {
                    for &candidate in PerspectiveGroupBy::ALL {
                        let selected = *group_by == candidate;
                        if pill_button(
                            ui,
                            palette,
                            candidate.label_zh(),
                            &format!("分组方式：{}", candidate.label_zh()),
                            selected,
                            accent,
                        ) && !selected
                        {
                            *group_by = candidate;
                            changed = true;
                        }
                    }
                });
            });

            ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

            // Sort By & Sort Order picker
            ui.column().w_fill().min_w(0).gap(6).children(|ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .flex_wrap()
                    .justify_between()
                    .items_center()
                    .gap(8)
                    .children(|ui| {
                        ui.text("排序依据")
                            .text_size(12)
                            .font_medium()
                            .text_color(palette.text_secondary);

                        // Asc / Desc segmented toggle
                        ui.row().gap(5).items_center().children(|ui| {
                            if let Some(next_order) =
                                sort_order_segmented_control(ui, palette, *sort_order, accent)
                                && next_order != *sort_order
                            {
                                *sort_order = next_order;
                                changed = true;
                            }
                        });
                    });

                ui.flow().w_fill().min_w(0).gap(5).children(|ui| {
                    for &candidate in PerspectiveSortBy::ALL {
                        let selected = *sort_by == candidate;
                        if pill_button(
                            ui,
                            palette,
                            candidate.label_zh(),
                            &format!("排序依据：{}", candidate.label_zh()),
                            selected,
                            accent,
                        ) && !selected
                        {
                            *sort_by = candidate;
                            changed = true;
                        }
                    }
                });

                if *sort_by == PerspectiveSortBy::Manual {
                    ui.text("手动顺序按工作区大纲原序排列，不受升序 / 降序影响。")
                        .w_fill()
                        .text_size(11)
                        .text_color(palette.text_muted);
                }
            });
        });

    changed
}

// ---------------------------------------------------------------------------
// 9. Reusable OmniFocus-Styled Compact Controls
// ---------------------------------------------------------------------------

fn leaf_accent_color(palette: &Palette, kind: LeafKind) -> Color {
    match kind {
        LeafKind::Status => {
            if palette.is_dark {
                Color::hex(0x7C88EE)
            } else {
                COLOR_INBOX
            }
        }
        LeafKind::Flagged => {
            if palette.is_dark {
                Color::hex(0xFB9E28)
            } else {
                COLOR_FLAGGED
            }
        }
        LeafKind::Tags => {
            if palette.is_dark {
                Color::hex(0x9E77ED)
            } else {
                COLOR_TAGS
            }
        }
        LeafKind::Project => {
            if palette.is_dark {
                Color::hex(0x53A8FF)
            } else {
                COLOR_PROJECTS
            }
        }
        LeafKind::Estimate => {
            if palette.is_dark {
                Color::hex(0x4ADE80)
            } else {
                Color::hex(0x16A34A)
            }
        }
        LeafKind::Date => {
            if palette.is_dark {
                Color::hex(0xF97066)
            } else {
                COLOR_FORECAST
            }
        }
    }
}

fn combinator_segmented_control(
    ui: &mut Ui<'_>,
    palette: &Palette,
    node_id: NodeId,
    current: GroupCombinator,
    accent: Color,
) -> Option<GroupCombinator> {
    let mut picked = None;
    ui.row()
        .p(2)
        .gap(2)
        .bg(palette.inspector_field_bg)
        .border(1, palette.inspector_border)
        .rounded(6)
        .items_center()
        .children(|ui| {
            for candidate in GroupCombinator::ALL {
                let active = candidate == current;
                let label = candidate.short_label();
                let aria = format!("条件组 #{node_id} 逻辑：{label}");
                let width = estimate_pill_width(label, 14.0);
                let resp = focusable_button_canvas(ui, width, 22.0, &[Key::Space, Key::Enter])
                    .aria_role(Role::Button)
                    .aria_label(&aria)
                    .aria_value(if active { "已选中" } else { "未选中" })
                    .rounded(5)
                    .paint(|p| {
                        let (w, h) = p.size();
                        let hovered = p.response().hovered();
                        let pressed = p.response().pressed();
                        if active {
                            p.rounded(Rect::new(0.0, 0.0, w, h), 5.0, accent);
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
                        let font = if active {
                            Font::ui(11.0).weight(FontWeight::SEMIBOLD)
                        } else {
                            Font::ui(11.0)
                        };
                        let fg = if active {
                            COLOR_WHITE
                        } else {
                            palette.text_secondary
                        };
                        let tw = p.measure(font, label);
                        p.text(font, (((w - tw) / 2.0).max(2.0), 4.0), label, fg);
                    });
                if resp.hovered() {
                    ui.set_cursor(CursorIcon::Pointer);
                }
                ui.tooltip(&resp, candidate.description());
                if canvas_activated(ui, &resp, false) {
                    picked = Some(candidate);
                }
            }
        });
    picked
}

fn sort_order_segmented_control(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: SortOrder,
    accent: Color,
) -> Option<SortOrder> {
    let mut picked = None;
    ui.row()
        .p(2)
        .gap(2)
        .bg(palette.inspector_field_bg)
        .border(1, palette.inspector_border)
        .rounded(6)
        .items_center()
        .children(|ui| {
            for (order, icon, label) in [
                (SortOrder::Asc, IconName::ArrowUp, "升序"),
                (SortOrder::Desc, IconName::ArrowDown, "降序"),
            ] {
                let active = order == current;
                let width = 58.0;
                let resp = focusable_button_canvas(ui, width, 22.0, &[Key::Space, Key::Enter])
                    .aria_role(Role::Button)
                    .aria_label(format!("排序方向：{label}"))
                    .aria_value(if active { "已选中" } else { "未选中" })
                    .rounded(5)
                    .paint(|p| {
                        let (w, h) = p.size();
                        let hovered = p.response().hovered();
                        let pressed = p.response().pressed();
                        if active {
                            p.rounded(Rect::new(0.0, 0.0, w, h), 5.0, accent);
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
                        let fg = if active {
                            COLOR_WHITE
                        } else {
                            palette.text_secondary
                        };
                        let font = if active {
                            Font::ui(11.0).weight(FontWeight::SEMIBOLD)
                        } else {
                            Font::ui(11.0)
                        };
                        let tw = p.measure(font, label);
                        let content_w = 12.0 + 3.0 + tw;
                        let start_x = ((w - content_w) / 2.0).max(4.0);
                        p.icon(icon, Rect::new(start_x, 5.0, 12.0, 12.0), fg);
                        p.text(font, (start_x + 15.0, 4.0), label, fg);
                    });
                if resp.hovered() {
                    ui.set_cursor(CursorIcon::Pointer);
                }
                if canvas_activated(ui, &resp, false) {
                    picked = Some(order);
                }
            }
        });
    picked
}

fn pill_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    label: &str,
    aria_label: &str,
    selected: bool,
    accent: Color,
) -> bool {
    let width = estimate_pill_width(label, 16.0);
    let height = 24.0;
    let resp = focusable_button_canvas(ui, width, height, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if selected { "已选中" } else { "未选中" })
        .rounded(6)
        .paint(|p| {
            let (w, h) = p.size();
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            let (bg, border, fg) = if selected {
                let fill = if pressed {
                    accent.mix(COLOR_WHITE, 0.14)
                } else if hovered {
                    accent.mix(COLOR_WHITE, 0.08)
                } else {
                    accent
                };
                (fill, accent, COLOR_WHITE)
            } else {
                let fill = if pressed {
                    palette.inspector_seg_pressed_bg
                } else if hovered {
                    palette.inspector_seg_hover_bg
                } else {
                    palette.inspector_pill_bg
                };
                (fill, palette.inspector_border, palette.text_primary)
            };
            p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, border);
            p.rounded(
                Rect::new(1.0, 1.0, (w - 2.0).max(0.0), (h - 2.0).max(0.0)),
                5.0,
                bg,
            );
            let font = if selected {
                Font::ui(11.0).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(11.0)
            };
            let tw = p.measure(font, label);
            p.text(font, (((w - tw) / 2.0).max(4.0), 5.0), label, fg);
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    canvas_activated(ui, &resp, false)
}

#[allow(clippy::too_many_arguments)]
fn small_action_chip(
    ui: &mut Ui<'_>,
    palette: &Palette,
    icon: IconName,
    label: &str,
    aria_label: &str,
    tooltip: &str,
    disabled: bool,
    accent: Color,
) -> bool {
    let width = estimate_pill_width(label, 28.0);
    let height = 24.0;
    let resp = focusable_button_canvas(ui, width, height, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if disabled { "已禁用" } else { "可用" })
        .rounded(6)
        .paint(|p| {
            let (w, h) = p.size();
            let hovered = !disabled && p.response().hovered();
            let pressed = !disabled && p.response().pressed();
            let (bg, border, fg) = if disabled {
                (
                    palette.inspector_pill_bg.alpha(0.5),
                    palette.inspector_border.alpha(0.6),
                    palette.text_muted,
                )
            } else if pressed {
                (
                    accent.alpha(if palette.is_dark { 0.28 } else { 0.18 }),
                    accent.alpha(0.6),
                    accent,
                )
            } else if hovered {
                (
                    accent.alpha(if palette.is_dark { 0.20 } else { 0.12 }),
                    accent.alpha(0.5),
                    accent,
                )
            } else {
                (
                    accent.alpha(if palette.is_dark { 0.12 } else { 0.08 }),
                    accent.alpha(0.35),
                    accent,
                )
            };
            p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, border);
            p.rounded(
                Rect::new(1.0, 1.0, (w - 2.0).max(0.0), (h - 2.0).max(0.0)),
                5.0,
                bg,
            );
            let font = Font::ui(11.0).weight(FontWeight::MEDIUM);
            let tw = p.measure(font, label);
            let content_w = 12.0 + 4.0 + tw;
            let start_x = ((w - content_w) / 2.0).max(5.0);
            p.icon(icon, Rect::new(start_x, 6.0, 12.0, 12.0), fg);
            p.text(font, (start_x + 16.0, 5.0), label, fg);
        });
    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, disabled)
}

fn compact_icon_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    icon: IconName,
    aria_label: &str,
    tooltip: &str,
    disabled: bool,
    danger: bool,
) -> bool {
    const SIZE: f32 = 24.0;
    let resp = focusable_button_canvas(ui, SIZE, SIZE, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .rounded(6)
        .paint(|p| {
            let hovered = !disabled && p.response().hovered();
            let pressed = !disabled && p.response().pressed();
            let bg: Option<Color> = if pressed {
                Some(if danger {
                    palette.overdue.alpha(0.22)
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
            p.icon(icon, Rect::new(5.0, 5.0, 14.0, 14.0), color);
        });
    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, disabled)
}

/// Estimates a compact, non-truncating pill width for mixed CJK/ASCII 11px labels.
fn estimate_pill_width(label: &str, padding: f32) -> f32 {
    let text_px: f32 = label
        .chars()
        .map(|ch| if ch.is_ascii() { 6.8 } else { 11.6 })
        .sum();
    (text_px + padding).ceil().max(38.0)
}

// ---------------------------------------------------------------------------
// 10. Comprehensive Unit & `cpui::Offscreen` Interaction Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use chrono::{FixedOffset, NaiveDate, NaiveDateTime};
    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{App, Context, Key, Offscreen, Theme, Ui};
    use fovea_core::{
        CreateTaskInput, DateCondition, EstimateCondition, InsertPosition,
        MAX_PERSPECTIVE_RELATIVE_DAYS, Perspective, PerspectiveContext, PerspectiveGroupBy,
        PerspectiveRule, PerspectiveSortBy, PerspectiveSpec, ProjectCondition, SortOrder,
        StatusCondition, Storage, TagCondition, TaskDateField, UtcTimestamp, evaluate_perspective,
    };
    use uuid::Uuid;

    use super::{
        DateMatchMode, EstimateMatchMode, GroupCombinator, LeafKind, MAX_EDITOR_NESTING_DEPTH,
        PerspectiveEditorAction, PerspectiveEditorContext, PerspectiveEditorState,
        PerspectivePreset, ProjectMatchMode, RuleDraftKind, TagMatchMode,
        render_perspective_editor_modal,
    };

    fn new_headless_context(mut theme: Theme) -> Context {
        theme.motion = 0.0;
        Context::new(theme)
    }

    struct EditorTestHarness {
        state: PerspectiveEditorState,
        tags: Vec<(Uuid, String)>,
        projects: Vec<(Uuid, String)>,
        preview_count: usize,
        actions: Vec<PerspectiveEditorAction>,
    }

    impl App for EditorTestHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let ctx = PerspectiveEditorContext {
                available_tags: &self.tags,
                available_projects: &self.projects,
                preview_match_count: self.preview_count,
            };
            let emitted = render_perspective_editor_modal(ui, &mut self.state, &ctx);
            self.actions.extend(emitted);
        }
    }

    fn settle_frames(ctx: &mut Context, target: &mut Offscreen, app: &mut EditorTestHarness) {
        ctx.input.pointer = None;
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.input.down = false;
        ctx.input.keys.clear();
        ctx.input.text.clear();
        for _ in 0..2 {
            assert!(ctx.frame(target, app).drawn);
        }
    }

    fn find_node_bounds(ctx: &Context, role: Role, label: &str) -> Option<AccessRect> {
        let tree = ctx.accessibility();
        tree.nodes
            .iter()
            .find(|(_, node)| node.role() == role && node.label() == Some(label))
            .and_then(|(_, node)| node.bounds())
    }

    fn has_label_text(ctx: &Context, needle: &str) -> bool {
        let tree = ctx.accessibility();
        tree.nodes.iter().any(|(_, node)| {
            node.value().is_some_and(|v| v.contains(needle))
                || node.label().is_some_and(|l| l.contains(needle))
        })
    }

    fn click_node(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut EditorTestHarness,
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
        ctx.input.pressed = false;
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(target, app).drawn);
        settle_frames(ctx, target, app);
    }

    fn press_key(ctx: &mut Context, target: &mut Offscreen, app: &mut EditorTestHarness, key: Key) {
        ctx.input.pointer = None;
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.input.down = false;
        ctx.input.keys.clear();
        ctx.input.keys.push(key);
        assert!(ctx.frame(target, app).drawn);
        settle_frames(ctx, target, app);
    }

    fn make_persisted_perspective(
        title: &str,
        icon: Option<&str>,
        spec: &PerspectiveSpec,
    ) -> Perspective {
        let now = UtcTimestamp::now();
        Perspective {
            id: Uuid::new_v4(),
            title: title.to_string(),
            icon: icon.map(str::to_string),
            sort_key: "a0".to_string(),
            filter_rules_json: spec.filter_rules_json().expect("encode spec rules"),
            group_by: spec.group_by.to_column().map(str::to_string),
            sort_by: spec.sort_by.to_column().map(str::to_string),
            sort_order: spec.sort_order,
            created_at: now.clone(),
            modified_at: now,
            deleted_at: None,
        }
    }

    // -----------------------------------------------------------------------
    // Test 1: Full 3-level nested lossless round-trip covering EVERY leaf type
    // -----------------------------------------------------------------------
    #[test]
    fn lossless_round_trip_three_level_nested_all_leaf_types() {
        let tag_a = Uuid::new_v4();
        let tag_b = Uuid::new_v4();
        let tag_orphan = Uuid::new_v4();
        let proj_a = Uuid::new_v4();
        let proj_orphan = Uuid::new_v4();
        let d1 = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let d2 = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
        let d3 = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();

        let original_rule = PerspectiveRule::all([
            PerspectiveRule::Status(StatusCondition::NextAction),
            PerspectiveRule::Flagged(true),
            PerspectiveRule::any([
                PerspectiveRule::Tags(TagCondition::AllOf(vec![tag_a, tag_b])),
                PerspectiveRule::Tags(TagCondition::AnyOf(vec![tag_orphan])),
                PerspectiveRule::Tags(TagCondition::NoneOf(vec![tag_b])),
                PerspectiveRule::Tags(TagCondition::Untagged),
                PerspectiveRule::Project(ProjectCondition::AnyOf(vec![proj_a, proj_orphan])),
                PerspectiveRule::Project(ProjectCondition::Inbox),
                PerspectiveRule::negate(PerspectiveRule::all([
                    PerspectiveRule::Status(StatusCondition::Blocked),
                    PerspectiveRule::Estimate(EstimateCondition::Between { min: 15, max: 45 }),
                    PerspectiveRule::date(
                        TaskDateField::Modified,
                        DateCondition::Between { start: d1, end: d3 },
                    ),
                ])),
            ]),
            PerspectiveRule::Estimate(EstimateCondition::AtMost(30)),
            PerspectiveRule::Estimate(EstimateCondition::AtLeast(5)),
            PerspectiveRule::Estimate(EstimateCondition::Missing),
            PerspectiveRule::date(TaskDateField::Due, DateCondition::NextDays(7)),
            PerspectiveRule::date(TaskDateField::Due, DateCondition::Overdue),
            PerspectiveRule::date(TaskDateField::Due, DateCondition::DueSoon),
            PerspectiveRule::date(TaskDateField::Due, DateCondition::Before(d2)),
            PerspectiveRule::date(TaskDateField::Defer, DateCondition::Today),
            PerspectiveRule::date(TaskDateField::Defer, DateCondition::After(d1)),
            PerspectiveRule::date(TaskDateField::Completed, DateCondition::LastDays(14)),
            PerspectiveRule::date(TaskDateField::Created, DateCondition::On(d2)),
            PerspectiveRule::date(TaskDateField::Created, DateCondition::Exists),
            PerspectiveRule::date(TaskDateField::Modified, DateCondition::Missing),
        ]);

        let original_spec = PerspectiveSpec {
            rule: original_rule.clone(),
            group_by: PerspectiveGroupBy::Project,
            sort_by: PerspectiveSortBy::Estimate,
            sort_order: SortOrder::Asc,
        };
        let perspective = make_persisted_perspective("深度复盘视图", Some("🎯"), &original_spec);

        let mut editor = PerspectiveEditorState::open_edit(&perspective)
            .expect("open_edit should decode full complex rule tree");
        assert!(editor.is_editing());
        assert_eq!(editor.editing_perspective_id(), Some(perspective.id));

        // Modify ONLY title and sort direction; leave the entire 3-level rule tree untouched.
        editor.title = "  深度复盘视图（已更新） ".to_string();
        editor.sort_order = SortOrder::Desc;

        let payload = editor
            .to_validated_payload()
            .expect("export should succeed losslessly");
        assert_eq!(payload.editing_id, Some(perspective.id));
        assert_eq!(payload.title, "深度复盘视图（已更新）");
        assert_eq!(payload.icon.as_deref(), Some("🎯"));
        assert_eq!(payload.spec.rule, original_rule);
        assert_eq!(payload.filter_rules_json, perspective.filter_rules_json);
        assert_eq!(payload.spec.group_by, PerspectiveGroupBy::Project);
        assert_eq!(payload.spec.sort_by, PerspectiveSortBy::Estimate);
        assert_eq!(payload.sort_order, SortOrder::Desc);

        // Confirm `fovea-core` Storage accepts the generated payloads end-to-end.
        let mut storage = Storage::open_in_memory().expect("in-memory sqlite");
        let created = storage
            .create_perspective(payload.to_create_input(InsertPosition::Back))
            .expect("storage create_perspective");
        let updated = storage
            .update_perspective(created.id, payload.to_update_input())
            .expect("storage update_perspective");
        assert_eq!(updated.filter_rules_json, perspective.filter_rules_json);
    }

    // -----------------------------------------------------------------------
    // Test 2: Bare leaf & `Not` root lossless round-trip
    // -----------------------------------------------------------------------
    #[test]
    fn lossless_round_trip_preserves_bare_leaf_and_not_root() {
        for rule in [
            PerspectiveRule::Flagged(false),
            PerspectiveRule::negate(PerspectiveRule::Status(StatusCondition::Dropped)),
        ] {
            let spec = PerspectiveSpec::new(rule.clone());
            let persisted = make_persisted_perspective("单根透视", None, &spec);
            let editor = PerspectiveEditorState::open_edit(&persisted).expect("open_edit");
            let payload = editor.to_validated_payload().expect("validate");
            assert_eq!(payload.spec.rule, rule);
            assert_eq!(payload.filter_rules_json, persisted.filter_rules_json);
        }
    }

    // -----------------------------------------------------------------------
    // Test 3: All 5 built-in presets produce valid, storage-persisted specs
    // -----------------------------------------------------------------------
    #[test]
    fn presets_build_valid_payloads_and_persist_in_storage() {
        let mut storage = Storage::open_in_memory().expect("in-memory sqlite");
        for preset in PerspectivePreset::ALL {
            let state = PerspectiveEditorState::open_from_preset(preset);
            assert!(!state.is_editing());
            assert_eq!(state.title, preset.default_title());
            let payload = state
                .to_validated_payload()
                .unwrap_or_else(|e| panic!("preset {:?} should be valid: {e}", preset));
            assert_eq!(payload.spec, preset.to_spec());
            let saved = storage
                .create_perspective(payload.to_create_input(InsertPosition::Back))
                .expect("storage should persist preset");
            let decoded = PerspectiveSpec::from_perspective(&saved).expect("decode stored preset");
            assert_eq!(decoded, preset.to_spec());
        }
    }

    // -----------------------------------------------------------------------
    // Test 4: Dynamic tree mutations (add, switch combinator, switch leaf, remove, depth guard)
    // -----------------------------------------------------------------------
    #[test]
    fn dynamic_tree_mutations_add_switch_remove_and_depth_guard() {
        let mut state = PerspectiveEditorState::open_from_preset(PerspectivePreset::BlankAvailable);
        let root_id = state.root.id;

        // Add a Flagged leaf and switch it to Estimate
        let leaf_id = state
            .add_leaf_to_group(root_id, LeafKind::Flagged)
            .expect("add flagged leaf");
        assert!(state.set_leaf_kind(leaf_id, LeafKind::Estimate));

        // Switch combinator All -> Any -> Not -> All while preserving both children
        assert!(state.set_group_combinator(root_id, GroupCombinator::Any));
        assert_eq!(state.root.kind.combinator(), Some(GroupCombinator::Any));
        assert!(state.set_group_combinator(root_id, GroupCombinator::Not));
        assert_eq!(state.root.kind.combinator(), Some(GroupCombinator::Not));
        assert!(state.set_group_combinator(root_id, GroupCombinator::All));
        let payload = state
            .to_validated_payload()
            .expect("valid after combinator toggles");
        assert!(matches!(payload.spec.rule, PerspectiveRule::All(_)));

        // Remove the newly added leaf
        assert!(state.remove_node(leaf_id));
        assert!(!state.remove_node(root_id), "root cannot be removed");

        // Nest groups up to MAX_EDITOR_NESTING_DEPTH (5), then verify 6th is blocked
        let mut current_parent = root_id;
        for _ in 1..MAX_EDITOR_NESTING_DEPTH {
            let child_group = state
                .add_nested_group(current_parent, GroupCombinator::Any)
                .expect("nested group within limit should succeed");
            current_parent = child_group;
        }
        assert_eq!(
            state.node_depth(current_parent),
            Some(MAX_EDITOR_NESTING_DEPTH)
        );
        assert_eq!(
            state.add_nested_group(current_parent, GroupCombinator::All),
            None,
            "adding a nested group beyond MAX_EDITOR_NESTING_DEPTH must be rejected"
        );
    }

    // -----------------------------------------------------------------------
    // Test 5: Validation rejects empty title, empty group, invalid dates, bad numbers
    // -----------------------------------------------------------------------
    #[test]
    fn validation_rejects_empty_title_empty_group_bad_dates_and_bad_estimates() {
        // 5a. Blank title
        let blank_title = PerspectiveEditorState::open_create();
        let err = blank_title
            .to_validated_payload()
            .expect_err("blank title must fail");
        assert!(err.contains("名称不能为空"), "unexpected error: {err}");

        // 5b. Empty group (after deleting sole child)
        let mut empty_group =
            PerspectiveEditorState::open_from_preset(PerspectivePreset::BlankAvailable);
        let first_child_id = match &empty_group.root.kind {
            RuleDraftKind::All(children) => children[0].id,
            _ => unreachable!(),
        };
        assert!(empty_group.remove_node(first_child_id));
        let err = empty_group
            .to_validated_payload()
            .expect_err("empty group must fail");
        assert!(err.contains("不能为空"), "unexpected error: {err}");

        // 5c. Malformed calendar date & inverted date range
        let mut bad_date =
            PerspectiveEditorState::open_from_preset(PerspectivePreset::BlankAvailable);
        bad_date.root.kind = RuleDraftKind::All(vec![super::RuleDraftNode {
            id: 99,
            kind: RuleDraftKind::Date {
                field: TaskDateField::Due,
                mode: DateMatchMode::On,
                days_text: "7".to_string(),
                date_text: "2026-02-30".to_string(),
                end_date_text: "2026-03-01".to_string(),
            },
        }]);
        assert!(bad_date.to_validated_payload().is_err());

        bad_date.root.kind = RuleDraftKind::All(vec![super::RuleDraftNode {
            id: 99,
            kind: RuleDraftKind::Date {
                field: TaskDateField::Due,
                mode: DateMatchMode::Between,
                days_text: "7".to_string(),
                date_text: "2026-12-20".to_string(),
                end_date_text: "2026-12-10".to_string(),
            },
        }]);
        let err = bad_date
            .to_validated_payload()
            .expect_err("start > end must fail");
        assert!(err.contains("不能晚于"), "unexpected error: {err}");

        // 5d. Relative days above MAX_PERSPECTIVE_RELATIVE_DAYS
        bad_date.root.kind = RuleDraftKind::All(vec![super::RuleDraftNode {
            id: 99,
            kind: RuleDraftKind::Date {
                field: TaskDateField::Due,
                mode: DateMatchMode::NextDays,
                days_text: (MAX_PERSPECTIVE_RELATIVE_DAYS + 1).to_string(),
                date_text: "2026-12-05".to_string(),
                end_date_text: "2026-12-12".to_string(),
            },
        }]);
        assert!(bad_date.to_validated_payload().is_err());

        // 5e. Overdue on non-Due date field
        bad_date.root.kind = RuleDraftKind::All(vec![super::RuleDraftNode {
            id: 99,
            kind: RuleDraftKind::Date {
                field: TaskDateField::Created,
                mode: DateMatchMode::Overdue,
                days_text: "7".to_string(),
                date_text: "2026-12-05".to_string(),
                end_date_text: "2026-12-12".to_string(),
            },
        }]);
        let err = bad_date
            .to_validated_payload()
            .expect_err("overdue on created must fail");
        assert!(err.contains("仅适用于"), "unexpected error: {err}");

        // 5f. Inverted estimate range & non-numeric minutes
        let mut bad_est =
            PerspectiveEditorState::open_from_preset(PerspectivePreset::BlankAvailable);
        bad_est.root.kind = RuleDraftKind::All(vec![super::RuleDraftNode {
            id: 100,
            kind: RuleDraftKind::Estimate {
                mode: EstimateMatchMode::Between,
                minutes_text: "60".to_string(),
                max_minutes_text: "15".to_string(),
            },
        }]);
        let err = bad_est
            .to_validated_payload()
            .expect_err("min > max must fail");
        assert!(err.contains("不能大于上限"), "unexpected error: {err}");

        bad_est.root.kind = RuleDraftKind::All(vec![super::RuleDraftNode {
            id: 100,
            kind: RuleDraftKind::Estimate {
                mode: EstimateMatchMode::AtMost,
                minutes_text: "abc".to_string(),
                max_minutes_text: "30".to_string(),
            },
        }]);
        assert!(bad_est.to_validated_payload().is_err());
    }

    // -----------------------------------------------------------------------
    // Test 6: Two-step delete confirmation state machine
    // -----------------------------------------------------------------------
    #[test]
    fn delete_two_step_confirmation_state_machine() {
        // Create mode ignores delete arming
        let mut create_state = PerspectiveEditorState::open_create();
        create_state.begin_delete_confirm();
        assert!(!create_state.confirming_delete);
        assert_eq!(create_state.confirm_delete(), None);

        // Edit mode requires arming before confirmation returns Some(id)
        let persisted =
            make_persisted_perspective("待删除透视", None, &PerspectiveSpec::doable_today());
        let mut edit_state = PerspectiveEditorState::open_edit(&persisted).expect("open_edit");
        assert_eq!(edit_state.confirm_delete(), None);

        edit_state.begin_delete_confirm();
        assert!(edit_state.confirming_delete);
        edit_state.cancel_delete_confirm();
        assert!(!edit_state.confirming_delete);
        assert_eq!(edit_state.confirm_delete(), None);

        edit_state.begin_delete_confirm();
        assert_eq!(edit_state.confirm_delete(), Some(persisted.id));
        assert!(!edit_state.confirming_delete);
    }

    // -----------------------------------------------------------------------
    // Test 7: Live preview evaluation against real `fovea-core` tasks
    // -----------------------------------------------------------------------
    #[test]
    fn live_preview_spec_evaluates_accurately_with_fovea_core() {
        let mut storage = Storage::open_in_memory().expect("in-memory sqlite");
        storage
            .create_task(CreateTaskInput {
                title: "快办标旗任务".to_string(),
                flagged: true,
                estimated_minutes: Some(10),
                ..CreateTaskInput::default()
            })
            .expect("create task 1");
        storage
            .create_task(CreateTaskInput {
                title: "长时未标旗任务".to_string(),
                flagged: false,
                estimated_minutes: Some(90),
                ..CreateTaskInput::default()
            })
            .expect("create task 2");

        let now_local =
            NaiveDateTime::parse_from_str("2026-12-05 10:00:00", "%Y-%m-%d %H:%M:%S").expect("now");
        let tasks = storage.list_workspace_tasks_at(now_local).expect("tasks");
        let eval_ctx = PerspectiveContext::new(now_local, FixedOffset::east_opt(8 * 3600).unwrap());

        let state_all = PerspectiveEditorState::open_from_preset(PerspectivePreset::BlankAvailable);
        let res_all =
            evaluate_perspective(&state_all.try_build_spec().unwrap(), &tasks, &eval_ctx).unwrap();
        assert_eq!(res_all.len(), 2);

        let state_quick = PerspectiveEditorState::open_from_preset(PerspectivePreset::QuickWins15m);
        let res_quick =
            evaluate_perspective(&state_quick.try_build_spec().unwrap(), &tasks, &eval_ctx)
                .unwrap();
        assert_eq!(res_quick.len(), 1);
        assert_eq!(tasks[res_quick.matches[0]].task.title, "快办标旗任务");
    }

    // -----------------------------------------------------------------------
    // Test 8: `cpui::Offscreen` Light & Dark themes render and dispatch Save
    // -----------------------------------------------------------------------
    #[test]
    fn offscreen_light_and_dark_themes_render_and_dispatch_save() {
        for theme in [Theme::light(), Theme::dark()] {
            let mut ctx = new_headless_context(theme);
            let mut target = Offscreen::new(960.0, 760.0, 1.0).expect("offscreen");
            let mut app = EditorTestHarness {
                state: PerspectiveEditorState::open_from_preset(PerspectivePreset::QuickWins15m),
                tags: vec![(Uuid::new_v4(), "电脑".to_string())],
                projects: vec![(Uuid::new_v4(), "核心产品".to_string())],
                preview_count: 12,
                actions: Vec::new(),
            };
            settle_frames(&mut ctx, &mut target, &mut app);

            assert!(has_label_text(&ctx, "新建自定义透视"));
            assert!(has_label_text(&ctx, "当前匹配 12 项动作"));

            click_node(&mut ctx, &mut target, &mut app, Role::Button, "保存透视");
            let saved = app.actions.iter().find_map(|a| match a {
                PerspectiveEditorAction::Save(p) => Some(p),
                _ => None,
            });
            let payload = saved.expect("clicking 保存透视 must emit Save action");
            assert_eq!(payload.title, "短时快办");
            assert_eq!(payload.spec, PerspectivePreset::QuickWins15m.to_spec());
        }
    }

    // -----------------------------------------------------------------------
    // Test 9: `cpui::Offscreen` leaf kind switches, tag/project/estimate clicks, combinator toggle
    // -----------------------------------------------------------------------
    #[test]
    fn offscreen_leaf_kind_switch_tag_project_estimate_and_combinator_clicks() {
        let tag_id = Uuid::new_v4();
        let proj_id = Uuid::new_v4();
        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(960.0, 820.0, 1.0).expect("offscreen");
        let mut app = EditorTestHarness {
            state: PerspectiveEditorState::open_from_preset(PerspectivePreset::BlankAvailable),
            tags: vec![(tag_id, "深度工作".to_string())],
            projects: vec![(proj_id, "v0.3 发布".to_string())],
            preview_count: 5,
            actions: Vec::new(),
        };
        settle_frames(&mut ctx, &mut target, &mut app);

        let root_id = app.state.root.id;
        let first_leaf_id = match &app.state.root.kind {
            RuleDraftKind::All(children) => children[0].id,
            _ => unreachable!(),
        };

        // Switch root combinator to `任一条件`
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            &format!("条件组 #{root_id} 逻辑：任一条件"),
        );
        assert_eq!(app.state.root.kind.combinator(), Some(GroupCombinator::Any));
        assert!(app.actions.contains(&PerspectiveEditorAction::DraftChanged));

        // Switch leaf #2 to Tags and pick tag capsule "深度工作"
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            &format!("条件 #{first_leaf_id} 类型：标签"),
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            &format!("条件 #{first_leaf_id} 标签：深度工作"),
        );
        match &app.state.root.kind {
            RuleDraftKind::Any(children) => match &children[0].kind {
                RuleDraftKind::Tags { mode, tag_ids } => {
                    assert_eq!(*mode, TagMatchMode::AnyOf);
                    assert_eq!(tag_ids, &[tag_id]);
                }
                other => panic!("expected Tags leaf, got {other:?}"),
            },
            other => panic!("expected Any root, got {other:?}"),
        }

        // Switch leaf to Project and pick project capsule "v0.3 发布"
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            &format!("条件 #{first_leaf_id} 类型：项目"),
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            &format!("条件 #{first_leaf_id} 项目：v0.3 发布"),
        );
        match &app.state.root.kind {
            RuleDraftKind::Any(children) => match &children[0].kind {
                RuleDraftKind::Project { mode, project_ids } => {
                    assert_eq!(*mode, ProjectMatchMode::AnyOf);
                    assert_eq!(project_ids, &[proj_id]);
                }
                other => panic!("expected Project leaf, got {other:?}"),
            },
            _ => unreachable!(),
        }

        // Switch leaf to Estimate and click quick preset 30m
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            &format!("条件 #{first_leaf_id} 类型：预计时长"),
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            &format!("条件 #{first_leaf_id} 预计时长快捷：30m"),
        );
        let payload = app.state.to_validated_payload().expect("valid payload");
        assert_eq!(
            payload.spec.rule,
            PerspectiveRule::any([PerspectiveRule::Estimate(EstimateCondition::AtMost(30))])
        );
    }

    // -----------------------------------------------------------------------
    // Test 10: `cpui::Offscreen` Date field switch safely coerces Due-only comparators
    // -----------------------------------------------------------------------
    #[test]
    fn offscreen_date_leaf_field_switch_coerces_overdue_to_today() {
        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(960.0, 820.0, 1.0).expect("offscreen");
        let mut state = PerspectiveEditorState::open_from_preset(PerspectivePreset::BlankAvailable);
        let leaf_id = match &state.root.kind {
            RuleDraftKind::All(c) => c[0].id,
            _ => unreachable!(),
        };
        assert!(state.set_leaf_kind(leaf_id, LeafKind::Date));
        let mut app = EditorTestHarness {
            state,
            tags: Vec::new(),
            projects: Vec::new(),
            preview_count: 3,
            actions: Vec::new(),
        };
        settle_frames(&mut ctx, &mut target, &mut app);

        // Select `已逾期` on `截止日期`
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            &format!("条件 #{leaf_id} 日期比较：已逾期"),
        );
        // Switch date field to `推迟日期` -> comparator must auto-coerce to `今天`
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            &format!("条件 #{leaf_id} 日期字段：推迟日期"),
        );
        let payload = app
            .state
            .to_validated_payload()
            .expect("coerced date condition must stay valid");
        assert_eq!(
            payload.spec.rule,
            PerspectiveRule::all([PerspectiveRule::date(
                TaskDateField::Defer,
                DateCondition::Today
            )])
        );
    }

    // -----------------------------------------------------------------------
    // Test 11: `cpui::Offscreen` GroupBy, SortBy, and SortOrder clicks
    // -----------------------------------------------------------------------
    #[test]
    fn offscreen_group_by_sort_by_and_sort_order_clicks() {
        let mut ctx = new_headless_context(Theme::dark());
        let mut target = Offscreen::new(960.0, 820.0, 1.0).expect("offscreen");
        let mut app = EditorTestHarness {
            state: PerspectiveEditorState::open_from_preset(PerspectivePreset::BlankAvailable),
            tags: Vec::new(),
            projects: Vec::new(),
            preview_count: 7,
            actions: Vec::new(),
        };
        settle_frames(&mut ctx, &mut target, &mut app);

        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "分组方式：按标签",
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "排序依据：截止日期",
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "排序方向：降序",
        );

        assert_eq!(app.state.group_by, PerspectiveGroupBy::Tag);
        assert_eq!(app.state.sort_by, PerspectiveSortBy::Due);
        assert_eq!(app.state.sort_order, SortOrder::Desc);

        click_node(&mut ctx, &mut target, &mut app, Role::Button, "保存透视");
        let payload = app
            .actions
            .iter()
            .find_map(|a| match a {
                PerspectiveEditorAction::Save(p) => Some(p),
                _ => None,
            })
            .expect("Save action emitted");
        assert_eq!(payload.group_by.as_deref(), Some("tag"));
        assert_eq!(payload.sort_by.as_deref(), Some("due"));
        assert_eq!(payload.sort_order, SortOrder::Desc);
    }

    // -----------------------------------------------------------------------
    // Test 12: `cpui::Offscreen` two-step delete confirmation & Escape handling
    // -----------------------------------------------------------------------
    #[test]
    fn offscreen_delete_confirmation_and_escape_handling() {
        let persisted =
            make_persisted_perspective("旧透视", None, &PerspectiveSpec::doable_today());
        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(960.0, 820.0, 1.0).expect("offscreen");
        let mut app = EditorTestHarness {
            state: PerspectiveEditorState::open_edit(&persisted).expect("open_edit"),
            tags: Vec::new(),
            projects: Vec::new(),
            preview_count: 4,
            actions: Vec::new(),
        };
        settle_frames(&mut ctx, &mut target, &mut app);

        // First click on `删除透视` arms confirmation without deleting
        click_node(&mut ctx, &mut target, &mut app, Role::Button, "删除透视");
        assert!(app.state.confirming_delete);
        assert!(app.state.is_open);
        assert!(
            !app.actions
                .iter()
                .any(|a| matches!(a, PerspectiveEditorAction::Delete(_)))
        );

        // Escape cancels delete confirmation first while keeping modal open
        press_key(&mut ctx, &mut target, &mut app, Key::Escape);
        assert!(!app.state.confirming_delete);
        assert!(app.state.is_open);

        // Second flow: arm then confirm deletion
        click_node(&mut ctx, &mut target, &mut app, Role::Button, "删除透视");
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "确认删除透视",
        );
        assert!(!app.state.is_open);
        assert!(
            app.actions
                .contains(&PerspectiveEditorAction::Delete(persisted.id))
        );
    }

    // -----------------------------------------------------------------------
    // Test 13: `cpui::Offscreen` Escape closes modal & validation blocks save
    // -----------------------------------------------------------------------
    #[test]
    fn offscreen_validation_error_blocks_save_and_escape_cancels() {
        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(960.0, 760.0, 1.0).expect("offscreen");
        let mut app = EditorTestHarness {
            state: PerspectiveEditorState::open_create(),
            tags: Vec::new(),
            projects: Vec::new(),
            preview_count: 0,
            actions: Vec::new(),
        };
        settle_frames(&mut ctx, &mut target, &mut app);

        // Save with blank title -> blocked with visible Chinese error banner
        click_node(&mut ctx, &mut target, &mut app, Role::Button, "保存透视");
        assert!(
            !app.actions
                .iter()
                .any(|a| matches!(a, PerspectiveEditorAction::Save(_)))
        );
        assert!(app.state.validation_error.is_some());
        assert!(has_label_text(&ctx, "透视名称不能为空"));

        // Press Escape -> closes modal and emits Cancel
        press_key(&mut ctx, &mut target, &mut app, Key::Escape);
        assert!(!app.state.is_open);
        assert!(app.actions.contains(&PerspectiveEditorAction::Cancel));
    }

    // -----------------------------------------------------------------------
    // Test 14: `cpui::Offscreen` narrow window & 150% DPI stress test (no layout crash/overflow)
    // -----------------------------------------------------------------------
    #[test]
    fn offscreen_narrow_window_layout_no_crash_and_controls_in_bounds() {
        let tags: Vec<(Uuid, String)> = (1..=6)
            .map(|i| (Uuid::new_v4(), format!("工作标签{i}")))
            .collect();
        let projects: Vec<(Uuid, String)> = (1..=5)
            .map(|i| (Uuid::new_v4(), format!("长期规划项目{i}")))
            .collect();

        let mut state =
            PerspectiveEditorState::open_from_preset(PerspectivePreset::DoableTodayCopy);
        let root_id = state.root.id;
        let g2 = state
            .add_nested_group(root_id, GroupCombinator::Any)
            .expect("nested group 2");
        let _ = state.add_leaf_to_group(g2, LeafKind::Tags);
        let g3 = state
            .add_nested_group(g2, GroupCombinator::Not)
            .expect("nested group 3");
        let _ = state.add_leaf_to_group(g3, LeafKind::Date);

        for (w, h, scale) in [(380.0_f32, 540.0_f32, 1.0_f32), (480.0, 560.0, 1.5)] {
            let mut ctx = new_headless_context(Theme::light());
            let mut target = Offscreen::new(w, h, scale).expect("narrow offscreen");
            let mut app = EditorTestHarness {
                state: state.clone(),
                tags: tags.clone(),
                projects: projects.clone(),
                preview_count: 9,
                actions: Vec::new(),
            };
            settle_frames(&mut ctx, &mut target, &mut app);

            let save_bounds = find_node_bounds(&ctx, Role::Button, "保存透视")
                .expect("保存透视 button must render in narrow window");
            let cancel_bounds = find_node_bounds(&ctx, Role::Button, "取消编辑透视")
                .expect("取消编辑透视 button must render in narrow window");

            for (name, b) in [("save", save_bounds), ("cancel", cancel_bounds)] {
                assert!(
                    b.x0.is_finite() && b.y0.is_finite() && b.x1 > b.x0 && b.y1 > b.y0,
                    "{name} button bounds must be valid: {b:?}"
                );
                assert!(
                    b.x1 <= f64::from(w) + 1.0 && b.y1 <= f64::from(h) + 1.0,
                    "{name} button ({b:?}) must stay within narrow viewport ({w}x{h})"
                );
            }
        }
    }

    // -----------------------------------------------------------------------
    // Test 15: `cpui::Offscreen` Chinese title typing + add/delete rule UI buttons
    // -----------------------------------------------------------------------
    #[test]
    fn offscreen_chinese_title_input_and_add_delete_rule_buttons() {
        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(960.0, 820.0, 1.0).expect("offscreen");
        let mut app = EditorTestHarness {
            state: PerspectiveEditorState::open_create(),
            tags: Vec::new(),
            projects: Vec::new(),
            preview_count: 6,
            actions: Vec::new(),
        };
        settle_frames(&mut ctx, &mut target, &mut app);

        let root_id = app.state.root.id;

        // Focus `透视名称` input and type Chinese title
        let input_bounds = find_node_bounds(&ctx, Role::TextInput, "透视名称")
            .expect("title text input must exist");
        let center = (
            ((input_bounds.x0 + input_bounds.x1) / 2.0) as f32,
            ((input_bounds.y0 + input_bounds.y1) / 2.0) as f32,
        );
        ctx.input.pointer = Some(center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.pressed = false;
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.pointer = None;
        ctx.input.released = false;
        ctx.input.text.push_str("本周冲刺清单");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        settle_frames(&mut ctx, &mut target, &mut app);
        assert_eq!(app.state.title, "本周冲刺清单");

        // Click `+ 添加条件` and `+ 嵌套组` on root group
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            &format!("条件组 #{root_id} 添加条件"),
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            &format!("条件组 #{root_id} 添加嵌套条件组"),
        );

        let added_leaf_id = match &app.state.root.kind {
            RuleDraftKind::All(children) => {
                assert_eq!(children.len(), 3);
                children[1].id
            }
            other => panic!("expected All root, got {other:?}"),
        };

        // Delete the second leaf via UI trash button
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            &format!("删除条件 #{added_leaf_id}"),
        );
        match &app.state.root.kind {
            RuleDraftKind::All(children) => assert_eq!(children.len(), 2),
            other => panic!("expected All root, got {other:?}"),
        }

        // Save succeeds with the typed Chinese title
        click_node(&mut ctx, &mut target, &mut app, Role::Button, "保存透视");
        let saved = app
            .actions
            .iter()
            .find_map(|a| match a {
                PerspectiveEditorAction::Save(p) => Some(p),
                _ => None,
            })
            .expect("Save should succeed");
        assert_eq!(saved.title, "本周冲刺清单");
    }

    #[test]
    fn opt17_editor_planned_date_field_round_trip_and_overdue_auto_reset() {
        // Planned supports general date comparators and strictly excludes Overdue / DueSoon.
        let planned_modes = DateMatchMode::options_for(TaskDateField::Planned);
        assert!(planned_modes.contains(&DateMatchMode::Today));
        assert!(planned_modes.contains(&DateMatchMode::NextDays));
        assert!(planned_modes.contains(&DateMatchMode::LastDays));
        assert!(planned_modes.contains(&DateMatchMode::Exists));
        assert!(planned_modes.contains(&DateMatchMode::Missing));
        assert!(!planned_modes.contains(&DateMatchMode::Overdue));
        assert!(!planned_modes.contains(&DateMatchMode::DueSoon));

        // Lossless round-trip of a perspective filtering by TaskDateField::Planned.
        let spec = PerspectiveSpec {
            rule: PerspectiveRule::all([
                PerspectiveRule::Status(StatusCondition::Available),
                PerspectiveRule::date(TaskDateField::Planned, DateCondition::NextDays(5)),
            ]),
            group_by: PerspectiveGroupBy::None,
            sort_by: PerspectiveSortBy::Manual,
            sort_order: SortOrder::Asc,
        };
        let state = PerspectiveEditorState::open_from_spec("本周计划清单", None, spec.clone());
        let payload = state
            .to_validated_payload()
            .expect("planned date perspective must validate");
        assert_eq!(payload.spec, spec);
        assert!(payload.filter_rules_json.contains(r#""field":"planned""#));

        // Invalid Overdue on Planned is rejected with a Simplified Chinese message.
        let mut bad_state = PerspectiveEditorState::open_create();
        bad_state.title = "非法逾期计划".to_string();
        bad_state.root = super::RuleDraftNode {
            id: 1,
            kind: RuleDraftKind::Date {
                field: TaskDateField::Planned,
                mode: DateMatchMode::Overdue,
                days_text: "7".to_string(),
                date_text: "2026-12-08".to_string(),
                end_date_text: "2026-12-15".to_string(),
            },
        };
        let err = bad_state.to_validated_payload().unwrap_err();
        assert!(err.contains("截止日期"));
        assert!(err.contains("计划日期"));
    }

    #[test]
    fn opt17_editor_offscreen_displays_planned_date_option_and_30_frame_steady_repaint() {
        let mut target = Offscreen::new(1120.0, 820.0, 1.0).expect("offscreen");
        let mut ctx = new_headless_context(Theme::light());
        let spec = PerspectiveSpec {
            rule: PerspectiveRule::all([PerspectiveRule::date(
                TaskDateField::Due,
                DateCondition::Overdue,
            )]),
            group_by: PerspectiveGroupBy::None,
            sort_by: PerspectiveSortBy::Manual,
            sort_order: SortOrder::Asc,
        };
        let mut app = EditorTestHarness {
            state: PerspectiveEditorState::open_from_spec("今日计划透视", None, spec),
            tags: Vec::new(),
            projects: Vec::new(),
            preview_count: 1,
            actions: Vec::new(),
        };
        settle_frames(&mut ctx, &mut target, &mut app);

        let leaf_id = match &app.state.root.kind {
            RuleDraftKind::All(children) => children[0].id,
            other => panic!("expected All root, got {other:?}"),
        };
        let field_btn = format!("条件 #{leaf_id} 日期字段：计划日期");
        assert!(
            find_node_bounds(&ctx, Role::Button, &field_btn).is_some(),
            "date field picker must expose 计划日期 button"
        );
        // Clicking `计划日期` switches field from Due(Overdue) to Planned(Today).
        click_node(&mut ctx, &mut target, &mut app, Role::Button, &field_btn);
        match &app.state.root.kind {
            RuleDraftKind::All(children) => match &children[0].kind {
                RuleDraftKind::Date { field, mode, .. } => {
                    assert_eq!(*field, TaskDateField::Planned);
                    assert_eq!(*mode, DateMatchMode::Today);
                }
                other => panic!("expected Date leaf, got {other:?}"),
            },
            other => panic!("expected All root, got {other:?}"),
        }
        settle_frames(&mut ctx, &mut target, &mut app);

        // 30 consecutive idle frames must report repaint == false.
        for frame_idx in 0..30 {
            let out = ctx.frame(&mut target, &mut app);
            assert!(out.drawn);
            assert!(
                !out.repaint,
                "frame #{frame_idx}: steady-state perspective editor must not request repaint"
            );
        }
    }
}
