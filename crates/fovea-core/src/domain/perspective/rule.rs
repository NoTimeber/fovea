//! Rule tree and leaf condition types for custom perspectives.
//!
//! The normative semantics of every node live in the parent module docs
//! ([`crate::domain::perspective`]); this file only defines the types, their stable snake_case
//! names, their Simplified Chinese labels, and structural validation.

use std::fmt;
use std::str::FromStr;

use chrono::{Datelike, NaiveDate};
use uuid::Uuid;

use crate::error::{CoreError, CoreResult};

/// Maximum nesting depth of a rule tree. A leaf has depth 1 and every `All` / `Any` / `Not`
/// adds one level.
///
/// Sixteen levels are far more than any hand-built filter needs, while keeping the recursive
/// evaluator, validator, and JSON codec comfortably inside the default thread stack.
pub const MAX_PERSPECTIVE_RULE_DEPTH: usize = 16;

/// Largest `N` accepted by the relative `next_days(N)` / `last_days(N)` date conditions
/// (100 years), so a malformed rule cannot request an absurd calendar window.
pub const MAX_PERSPECTIVE_RELATIVE_DAYS: u32 = 36_500;

/// JSON path of the root rule node, used as the prefix of every validation message so errors
/// from hand-built rules and from parsed JSON point at the same place.
pub(super) const ROOT_PATH: &str = "$.rule";

/// Builds the uniform [`CoreError::Validation`] used for every malformed rule.
pub(super) fn rule_error(path: &str, detail: impl fmt::Display) -> CoreError {
    CoreError::Validation(format!("invalid perspective rule at {path}: {detail}"))
}

/// Boolean filter tree stored in `perspectives.filter_rules_json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PerspectiveRule {
    /// Logical AND. Matches when every child matches; an empty list matches every task.
    All(Vec<PerspectiveRule>),
    /// Logical OR. Matches when at least one child matches; an empty list matches no task.
    Any(Vec<PerspectiveRule>),
    /// Logical NOT of a single child.
    Not(Box<PerspectiveRule>),
    /// Orthogonal task state (availability, next action, lifecycle).
    Status(StatusCondition),
    /// Directly attached tags.
    Tags(TagCondition),
    /// Owning project or Inbox.
    Project(ProjectCondition),
    /// Effective flag (own, ancestor task, or project) equals the given value.
    Flagged(bool),
    /// The task's own estimated duration.
    Estimate(EstimateCondition),
    /// A calendar or instant condition on one of the task's date fields.
    Date {
        field: TaskDateField,
        condition: DateCondition,
    },
}

impl Default for PerspectiveRule {
    fn default() -> Self {
        Self::match_all()
    }
}

impl PerspectiveRule {
    /// The canonical "match every task" rule: an empty `All`.
    pub fn match_all() -> Self {
        Self::All(Vec::new())
    }

    /// Builds an AND node from any iterator of child rules.
    pub fn all(rules: impl IntoIterator<Item = Self>) -> Self {
        Self::All(rules.into_iter().collect())
    }

    /// Builds an OR node from any iterator of child rules.
    pub fn any(rules: impl IntoIterator<Item = Self>) -> Self {
        Self::Any(rules.into_iter().collect())
    }

    /// Wraps `rule` in a NOT node.
    pub fn negate(rule: Self) -> Self {
        Self::Not(Box::new(rule))
    }

    /// Builds a date leaf.
    pub fn date(field: TaskDateField, condition: DateCondition) -> Self {
        Self::Date { field, condition }
    }

    /// Checks structural invariants: nesting depth, numeric ranges, date ranges, and
    /// field/condition compatibility.
    ///
    /// Recursion stops as soon as [`MAX_PERSPECTIVE_RULE_DEPTH`] is exceeded, so even a
    /// pathologically deep hand-built tree is rejected without exhausting the stack.
    pub fn validate(&self) -> CoreResult<()> {
        validate_node(self, ROOT_PATH, 1)
    }
}

fn validate_node(rule: &PerspectiveRule, path: &str, depth: usize) -> CoreResult<()> {
    if depth > MAX_PERSPECTIVE_RULE_DEPTH {
        return Err(depth_error(path));
    }
    match rule {
        PerspectiveRule::All(children) | PerspectiveRule::Any(children) => {
            for (index, child) in children.iter().enumerate() {
                validate_node(child, &format!("{path}.rules[{index}]"), depth + 1)?;
            }
            Ok(())
        }
        PerspectiveRule::Not(child) => validate_node(child, &format!("{path}.rule"), depth + 1),
        leaf => validate_leaf(leaf, path),
    }
}

pub(super) fn depth_error(path: &str) -> CoreError {
    rule_error(
        path,
        format!("rule nesting exceeds the maximum depth of {MAX_PERSPECTIVE_RULE_DEPTH}"),
    )
}

/// Validates the value constraints of a single leaf (composite nodes are accepted as-is).
pub(super) fn validate_leaf(rule: &PerspectiveRule, path: &str) -> CoreResult<()> {
    match rule {
        PerspectiveRule::Estimate(EstimateCondition::Between { min, max }) if min > max => {
            Err(rule_error(
                path,
                format!("estimate min {min} is greater than max {max}"),
            ))
        }
        PerspectiveRule::Date { field, condition } => validate_date(*field, condition, path),
        _ => Ok(()),
    }
}

fn validate_date(field: TaskDateField, condition: &DateCondition, path: &str) -> CoreResult<()> {
    match condition {
        DateCondition::Before(date) | DateCondition::On(date) | DateCondition::After(date) => {
            validate_calendar_date(*date, path)
        }
        DateCondition::Between { start, end } => {
            validate_calendar_date(*start, path)?;
            validate_calendar_date(*end, path)?;
            if start > end {
                return Err(rule_error(
                    path,
                    format!(
                        "date range start {} is after end {}",
                        format_date(*start),
                        format_date(*end)
                    ),
                ));
            }
            Ok(())
        }
        DateCondition::NextDays(days) | DateCondition::LastDays(days)
            if *days > MAX_PERSPECTIVE_RELATIVE_DAYS =>
        {
            Err(rule_error(
                path,
                format!(
                    "relative day count {days} must be at most {MAX_PERSPECTIVE_RELATIVE_DAYS}"
                ),
            ))
        }
        DateCondition::Overdue | DateCondition::DueSoon if field != TaskDateField::Due => {
            Err(rule_error(
                path,
                format!(
                    "'{}' only applies to the due date, not '{}'",
                    condition.match_str(),
                    field.as_str()
                ),
            ))
        }
        _ => Ok(()),
    }
}

/// Absolute dates must stay inside the 4-digit years used by every other schedule value, so
/// they serialize as fixed-width `YYYY-MM-DD` and compare consistently.
fn validate_calendar_date(date: NaiveDate, path: &str) -> CoreResult<()> {
    if (0..=9999).contains(&date.year()) {
        Ok(())
    } else {
        Err(rule_error(
            path,
            format!(
                "date year {} is outside the supported range 0000..=9999",
                date.year()
            ),
        ))
    }
}

/// Formats a calendar date as canonical `YYYY-MM-DD`.
pub(super) fn format_date(date: NaiveDate) -> String {
    date.format("%Y-%m-%d").to_string()
}

/// Parses a strict, fixed-width `YYYY-MM-DD` calendar date (no time, no offset).
pub(super) fn parse_ymd(raw: &str) -> Option<NaiveDate> {
    let bytes = raw.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let number = |range: std::ops::Range<usize>| -> Option<u32> {
        bytes[range].iter().try_fold(0u32, |acc, &byte| {
            if byte.is_ascii_digit() {
                Some(acc * 10 + u32::from(byte - b'0'))
            } else {
                None
            }
        })
    };
    let year = i32::try_from(number(0..4)?).ok()?;
    NaiveDate::from_ymd_opt(year, number(5..7)?, number(8..10)?)
}

macro_rules! snake_case_enum {
    (
        $(#[$meta:meta])*
        $name:ident, $what:literal {
            $($(#[$vmeta:meta])* $variant:ident => $text:literal, $label:literal;)+
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $($(#[$vmeta])* $variant,)+
        }

        impl $name {
            /// Every variant in display order (for pickers in the UI).
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];

            /// Stable snake_case name used in the JSON encoding.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)+
                }
            }

            /// Simplified Chinese display label.
            pub const fn label_zh(self) -> &'static str {
                match self {
                    $(Self::$variant => $label,)+
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = CoreError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $($text => Ok(Self::$variant),)+
                    other => Err(CoreError::Validation(format!(
                        concat!("invalid ", $what, " '{}'; expected one of: {}"),
                        other,
                        Self::ALL
                            .iter()
                            .map(|v| v.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))),
                }
            }
        }
    };
}

pub(super) use snake_case_enum;

snake_case_enum! {
    /// Status leaf. Mirrors the built-in `显示` filters so a perspective agrees with them.
    StatusCondition, "perspective status" {
        /// `availability == Available`.
        Available => "available", "可执行";
        /// `availability == Available` and `is_next_action`.
        NextAction => "next_action", "下一步";
        /// `availability == Blocked` (includes tasks blocked by a closed project or ancestor).
        Blocked => "blocked", "被阻塞";
        /// Not effectively closed (task, project, and ancestors all open).
        Remaining => "remaining", "剩余";
        /// The task's own `completed_at` is set.
        Completed => "completed", "已完成";
        /// The task's own `dropped_at` is set.
        Dropped => "dropped", "已放弃";
    }
}

snake_case_enum! {
    /// Date field a [`DateCondition`] is evaluated against.
    TaskDateField, "perspective date field" {
        /// `effective.effective_due_at` (earliest due along project -> ancestors -> task).
        Due => "due", "截止日期";
        /// `effective.effective_planned_at` (nearest planned date along task -> ancestors -> project, `OPT-17`).
        Planned => "planned", "计划日期";
        /// `effective.effective_defer_at` (latest defer along project -> ancestors -> task).
        Defer => "defer", "推迟日期";
        /// `task.completed_at` (UTC, converted to the context time zone).
        Completed => "completed", "完成日期";
        /// `task.created_at` (UTC, converted to the context time zone).
        Created => "created", "创建日期";
        /// `task.modified_at` (UTC, converted to the context time zone).
        Modified => "modified", "修改日期";
    }
}

/// Tag leaf over the tags directly attached to a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagCondition {
    /// Carries at least one of the tags (empty list: never matches).
    AnyOf(Vec<Uuid>),
    /// Carries every one of the tags (empty list: always matches).
    AllOf(Vec<Uuid>),
    /// Carries none of the tags (empty list: always matches).
    NoneOf(Vec<Uuid>),
    /// Carries no tags at all.
    Untagged,
}

impl TagCondition {
    /// Stable snake_case name of the variant used in the JSON `match` field.
    pub const fn match_str(&self) -> &'static str {
        match self {
            Self::AnyOf(_) => "any_of",
            Self::AllOf(_) => "all_of",
            Self::NoneOf(_) => "none_of",
            Self::Untagged => "untagged",
        }
    }

    /// Tag ids referenced by the condition (`None` for [`TagCondition::Untagged`]).
    pub fn tag_ids(&self) -> Option<&[Uuid]> {
        match self {
            Self::AnyOf(ids) | Self::AllOf(ids) | Self::NoneOf(ids) => Some(ids),
            Self::Untagged => None,
        }
    }

    /// Simplified Chinese label of the variant (tag names are resolved by the UI).
    pub const fn label_zh(&self) -> &'static str {
        match self {
            Self::AnyOf(_) => "带有任一标签",
            Self::AllOf(_) => "带有全部标签",
            Self::NoneOf(_) => "不带这些标签",
            Self::Untagged => "无标签",
        }
    }
}

/// Project leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectCondition {
    /// `task.project_id` is one of the ids (Inbox tasks and an empty list never match).
    AnyOf(Vec<Uuid>),
    /// `task.project_id` is `None`.
    Inbox,
}

impl ProjectCondition {
    /// Stable snake_case name of the variant used in the JSON `match` field.
    pub const fn match_str(&self) -> &'static str {
        match self {
            Self::AnyOf(_) => "any_of",
            Self::Inbox => "inbox",
        }
    }

    /// Simplified Chinese label of the variant (project names are resolved by the UI).
    pub const fn label_zh(&self) -> &'static str {
        match self {
            Self::AnyOf(_) => "属于任一项目",
            Self::Inbox => "在收件箱",
        }
    }
}

/// Estimated-duration leaf over the task's own `estimated_minutes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EstimateCondition {
    /// `estimated_minutes <= n`.
    AtMost(u32),
    /// `estimated_minutes >= n`.
    AtLeast(u32),
    /// `min <= estimated_minutes <= max` (both inclusive, `min > max` is invalid).
    Between { min: u32, max: u32 },
    /// No estimate is set.
    Missing,
}

impl EstimateCondition {
    /// Stable snake_case name of the variant used in the JSON `match` field.
    pub const fn match_str(&self) -> &'static str {
        match self {
            Self::AtMost(_) => "at_most",
            Self::AtLeast(_) => "at_least",
            Self::Between { .. } => "between",
            Self::Missing => "missing",
        }
    }

    /// Simplified Chinese description, e.g. `预计时长不超过 30 分钟`.
    pub fn describe_zh(&self) -> String {
        match self {
            Self::AtMost(n) => format!("预计时长不超过 {n} 分钟"),
            Self::AtLeast(n) => format!("预计时长至少 {n} 分钟"),
            Self::Between { min, max } => format!("预计时长 {min}–{max} 分钟"),
            Self::Missing => "未设置预计时长".to_string(),
        }
    }
}

/// Date leaf condition. Calendar-day variants ignore the time of day; `Overdue` and `DueSoon`
/// compare the full due instant with the context clock and are only valid on
/// [`TaskDateField::Due`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateCondition {
    /// The field has a value.
    Exists,
    /// The field has no value.
    Missing,
    /// Local calendar date is strictly before the date.
    Before(NaiveDate),
    /// Local calendar date equals the date.
    On(NaiveDate),
    /// Local calendar date is strictly after the date.
    After(NaiveDate),
    /// `start <= date <= end`, both inclusive (`start > end` is invalid).
    Between { start: NaiveDate, end: NaiveDate },
    /// Local calendar date is today.
    Today,
    /// `today <= date <= today + N`.
    NextDays(u32),
    /// `today - N <= date <= today`.
    LastDays(u32),
    /// Due instant is strictly before now and the task is not effectively closed.
    Overdue,
    /// Due instant is within the context's due-soon window (same as `TaskUrgency::DueSoon`).
    DueSoon,
}

impl DateCondition {
    /// Stable snake_case name of the variant used in the JSON `match` field.
    pub const fn match_str(&self) -> &'static str {
        match self {
            Self::Exists => "exists",
            Self::Missing => "missing",
            Self::Before(_) => "before",
            Self::On(_) => "on",
            Self::After(_) => "after",
            Self::Between { .. } => "between",
            Self::Today => "today",
            Self::NextDays(_) => "next_days",
            Self::LastDays(_) => "last_days",
            Self::Overdue => "overdue",
            Self::DueSoon => "due_soon",
        }
    }

    /// Returns `true` for conditions that move with the context clock.
    pub const fn is_relative(&self) -> bool {
        matches!(
            self,
            Self::Today | Self::NextDays(_) | Self::LastDays(_) | Self::Overdue | Self::DueSoon
        )
    }

    /// Simplified Chinese description of the condition, e.g. `未来 3 天内`.
    pub fn describe_zh(&self) -> String {
        match self {
            Self::Exists => "已设置".to_string(),
            Self::Missing => "未设置".to_string(),
            Self::Before(date) => format!("早于 {}", format_date(*date)),
            Self::On(date) => format!("在 {}", format_date(*date)),
            Self::After(date) => format!("晚于 {}", format_date(*date)),
            Self::Between { start, end } => {
                format!("{} 至 {}", format_date(*start), format_date(*end))
            }
            Self::Today => "今天".to_string(),
            Self::NextDays(n) => format!("未来 {n} 天内"),
            Self::LastDays(n) => format!("过去 {n} 天内"),
            Self::Overdue => "已逾期".to_string(),
            Self::DueSoon => "即将到期".to_string(),
        }
    }
}
