//! Custom perspective rule model and evaluation engine (`F-53`).
//!
//! A perspective is a saved query over hydrated [`TaskItemView`]s. It stores no tasks, only a
//! boolean rule tree (`perspectives.filter_rules_json`), a grouping dimension
//! (`perspectives.group_by`), and a sort key plus direction (`perspectives.sort_by`,
//! `perspectives.sort_order`). Evaluation is pure and deterministic: the same
//! [`PerspectiveSpec`], task slice, and [`PerspectiveContext`] always produce the same groups in
//! the same order, so every rule below is unit-tested without a database or a real clock.
//!
//! The specification in this comment is normative. It was written before the implementation
//! (as the requirements' risk table asks for this engine) and the tests in
//! `perspective/tests.rs` check it clause by clause.
//!
//! # 1. Rule tree
//!
//! | Node | Matches when |
//! | --- | --- |
//! | [`PerspectiveRule::All`] (AND) | every child matches; an **empty `All` matches every task** |
//! | [`PerspectiveRule::Any`] (OR) | at least one child matches; an **empty `Any` matches no task** |
//! | [`PerspectiveRule::Not`] | its single child does not match |
//! | any other variant | its leaf condition holds (sections 2 to 6) |
//!
//! The empty cases follow ordinary boolean algebra (AND's identity is `true`, OR's is `false`),
//! so `All([])` is the canonical "match everything" rule ([`PerspectiveRule::match_all`]).
//!
//! **Depth.** A leaf has depth 1 and every `All` / `Any` / `Not` adds one level. Trees deeper
//! than [`MAX_PERSPECTIVE_RULE_DEPTH`] (16) are rejected with [`CoreError::Validation`] when
//! parsing JSON, when serializing, and before every evaluation; that also bounds the
//! evaluator's recursion.
//!
//! **Soft-deleted tasks** (`task.deleted_at` set) never match, not even `All([])`.
//!
//! # 2. Status
//!
//! Status conditions read the orthogonal state already computed on each view, so a perspective
//! agrees with the built-in `显示` filters ([`TaskViewFilter`]):
//!
//! | Condition | Matches when |
//! | --- | --- |
//! | `available` | `availability == Available` |
//! | `next_action` | `availability == Available` and `is_next_action` (= `TaskViewFilter::NextOnly`) |
//! | `blocked` | `availability == Blocked`; this includes open tasks blocked by a closed project or a closed ancestor |
//! | `remaining` | not [`TaskItemView::is_effectively_closed`] (= `TaskViewFilter::Remaining`) |
//! | `completed` | the task's own `completed_at` is set |
//! | `dropped` | the task's own `dropped_at` is set |
//!
//! Availability is computed when views are hydrated, so callers should hydrate with the same
//! `now_local` they put into the [`PerspectiveContext`].
//!
//! # 3. Tags and project
//!
//! Tag conditions look only at the tags directly attached to the task ([`TaskItemView::tags`]),
//! exactly like the built-in tag view: a parent tag does not match its children's tasks. For a
//! set `S` of tag ids:
//!
//! | Condition | Matches when | Empty `S` |
//! | --- | --- | --- |
//! | `any_of(S)` | the task carries at least one tag in `S` | never matches |
//! | `all_of(S)` | the task carries every tag in `S` | always matches |
//! | `none_of(S)` | the task carries no tag in `S` | always matches |
//! | `untagged` | the task carries no tags at all | n/a |
//!
//! Ids of deleted or unknown tags never match anything; duplicate ids are harmless.
//!
//! Project: `any_of(S)` matches when `task.project_id` is in `S` (Inbox tasks never match, an
//! empty `S` never matches); `inbox` matches when `task.project_id` is `None`.
//!
//! # 4. Flag
//!
//! `flagged(b)` matches when `effective.effective_flagged == b`. A task flagged only through an
//! ancestor task or its project counts as flagged (requirements: 有效旗标).
//!
//! # 5. Estimated duration
//!
//! Uses the task's own `estimated_minutes` (estimates are not inherited):
//!
//! | Condition | Matches when |
//! | --- | --- |
//! | `at_most(n)` | `estimate <= n` |
//! | `at_least(n)` | `estimate >= n` |
//! | `between(min, max)` | `min <= estimate <= max`, both ends inclusive; `min > max` is invalid |
//! | `missing` | no estimate |
//!
//! A task without an estimate never matches `at_most`, `at_least`, or `between`. `0` is a real
//! estimate.
//!
//! # 6. Dates
//!
//! | Field | Value |
//! | --- | --- |
//! | `due` | `effective.effective_due_at` (earliest along project -> ancestor tasks -> task) |
//! | `defer` | `effective.effective_defer_at` (latest along the same chain) |
//! | `completed` | `task.completed_at` |
//! | `created` | `task.created_at` |
//! | `modified` | `task.modified_at` |
//!
//! **Local calendar date.** `due` and `defer` are floating local wall-clock values and are used
//! as they are. `completed`, `created`, and `modified` are UTC audit timestamps; they are
//! converted into [`PerspectiveContext::time_zone`] (DST-aware when the caller passes
//! `chrono::Local`) before their date is taken. *Today* is `now_local.date()`; a day runs from
//! local 00:00 up to (not including) the next local 00:00.
//!
//! **Calendar-day conditions** compare only the calendar date; the time of day is ignored.
//! Because a date-only input is stored with a concrete time on that same day (the default time
//! for its kind, see [`DefaultTimes`](crate::domain::time::DefaultTimes)), a date-only value and
//! a timed value on the same day always behave identically here.
//!
//! | Condition | Matches when (`d` = the field's local date) |
//! | --- | --- |
//! | `exists` / `missing` | the field has / has no value |
//! | `before(D)` | `d < D` |
//! | `on(D)` | `d == D` |
//! | `after(D)` | `d > D` |
//! | `between(A, B)` | `A <= d <= B`, inclusive; `A > B` is invalid |
//! | `today` | `d == today` |
//! | `next_days(N)` | `today <= d <= today + N`; `N = 0` equals `today`; earlier days (including overdue ones) do not match |
//! | `last_days(N)` | `today - N <= d <= today` |
//!
//! A task without a value matches none of these except `missing`. `N` is at most
//! [`MAX_PERSPECTIVE_RELATIVE_DAYS`]; windows reaching past the ends of the calendar simply
//! stop there. Absolute dates are written `YYYY-MM-DD` with a year in `0000..=9999`.
//!
//! **Instant conditions** are only valid on `due` (anything else is a validation error). They
//! compare the full minute-precision due value with `now_local` and agree exactly with
//! [`TaskUrgency`](crate::domain::state::TaskUrgency):
//!
//! | Condition | Matches when |
//! | --- | --- |
//! | `overdue` | not effectively closed and `effective_due_at < now_local` |
//! | `due_soon` | not effectively closed and `now_local <= effective_due_at <= now_local + due_soon_days days`; `due_soon_days = 0` disables it |
//!
//! So a due date entered without a time (stored at the default time for due dates, 17:00 unless
//! changed in Preferences) is `today` all day but becomes `overdue` once `now_local` passes that
//! time, just as a 09:00 due does after 09:00. Completed or dropped tasks, and tasks in a
//! closed project or under a closed ancestor, are never overdue (已放弃任务不判逾期).
//!
//! # 7. Sorting
//!
//! Matches are sorted once by `sort_by` / `sort_order`; every group lists its tasks in that
//! order.
//!
//! - **The input slice order is the manual order.** `manual` keeps it (and ignores
//!   `sort_order`), and it is the final tie-break for every other key, which makes the order
//!   total and deterministic. Callers should pass tasks in outline order.
//! - **Missing values go last** (no due / defer / completion date, no estimate) in both
//!   directions; ties among them keep input order.
//! - **`desc` reverses only the primary key.** The input-order tie-break stays ascending, so
//!   `desc` is not simply the reverse of `asc`.
//!
//! | `sort_by` | Key |
//! | --- | --- |
//! | `manual` | input order |
//! | `due` / `defer` | effective due / defer date-time (minute precision) |
//! | `completed` / `created` / `modified` | the UTC timestamp |
//! | `title` | lowercased title in Unicode code-point order (no locale collation, so Chinese is not pinyin-sorted) |
//! | `estimate` | estimated minutes |
//! | `flagged` | effective flag; `asc` puts flagged tasks first |
//!
//! # 8. Grouping
//!
//! Groups appear in the fixed natural order of their dimension, independent of `sort_order`.
//! Empty groups are omitted, so a perspective without matches has no groups at all.
//!
//! | `group_by` | Groups, in order |
//! | --- | --- |
//! | `none` | a single `全部` group |
//! | `project` | `收件箱` first, then one group per project, ordered by the input position of the project's first matching task (outline order when tasks are passed in outline order) |
//! | `tag` | one group per tag, ordered by tag `sort_key`, then title, then id; then `无标签`. **A task with several tags appears in each of its tags' groups** but only once in [`PerspectiveResult::matches`]. Views do not carry the tag tree, so nested tags are not ordered as an outline |
//! | `due` / `defer` | [`DateBucket`]s of the local date: `过去` (before today), `今天`, `明天`, `未来 7 天` (today + 2 ..= today + 7), `更晚`, then `无截止日期` / `无推迟日期`. A due time that already passed today stays in `今天` |
//! | `flagged` | `已标注`, then `未标注` (effective flag) |
//! | `status` | availability: `可执行`, `被阻塞`, `已完成`, `已放弃` |
//!
//! # 9. Storage encoding
//!
//! - `filter_rules_json`: a versioned JSON document, see [`PerspectiveRule::to_json_string`] and
//!   the codec docs for the node format. Parsing is strict and every problem is a
//!   [`CoreError::Validation`] naming the JSON path.
//! - `group_by`: [`PerspectiveGroupBy::as_str`]; `NULL` means `none`.
//! - `sort_by`: [`PerspectiveSortBy::as_str`]; `NULL` means `manual`.
//! - `sort_order`: the existing [`SortOrder`].
//!
//! [`PerspectiveSpec::from_columns`] / [`PerspectiveSpec::from_perspective`] decode a stored
//! row; [`PerspectiveSpec::filter_rules_json`] and the `to_column` helpers encode one.
//!
//! # 10. 今天可做
//!
//! [`PerspectiveSpec::doable_today`] is the ready-made "doable today" view: tasks that are
//! **available now** and are **overdue, due today, deferred until today, or flagged**, grouped by
//! due bucket and sorted by due date ascending. [`PerspectiveSpec::doable_today_within`] adds an
//! estimated-duration cap (`estimate at_most n`) for a limited time slot; tasks without an
//! estimate are left out there because nobody knows whether they fit.
//!
//! [`TaskViewFilter`]: crate::domain::state::TaskViewFilter
//! [`CoreError::Validation`]: crate::error::CoreError::Validation

mod codec;
mod eval;
mod layout;
mod rule;
#[cfg(test)]
mod tests;

pub use codec::PERSPECTIVE_RULES_VERSION;
pub use layout::{
    DateBucket, PerspectiveGroup, PerspectiveGroupBy, PerspectiveGroupKey, PerspectiveSortBy,
};
pub use rule::{
    DateCondition, EstimateCondition, MAX_PERSPECTIVE_RELATIVE_DAYS, MAX_PERSPECTIVE_RULE_DEPTH,
    PerspectiveRule, ProjectCondition, StatusCondition, TagCondition, TaskDateField,
};

use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};

use crate::domain::models::{Perspective, SortOrder, TaskItemView};
use crate::domain::state::DEFAULT_DUE_SOON_DAYS;
use crate::error::CoreResult;

/// Default title for the ready-made [`PerspectiveSpec::doable_today`] perspective.
pub const DOABLE_TODAY_TITLE: &str = "今天可做";

/// Complete, decoded perspective configuration: rule tree, grouping, and sorting.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PerspectiveSpec {
    pub rule: PerspectiveRule,
    pub group_by: PerspectiveGroupBy,
    pub sort_by: PerspectiveSortBy,
    pub sort_order: SortOrder,
}

impl PerspectiveSpec {
    /// A spec with `rule`, no grouping, manual order, ascending.
    pub fn new(rule: PerspectiveRule) -> Self {
        Self {
            rule,
            ..Self::default()
        }
    }

    /// Decodes the raw `perspectives` columns. Fails with
    /// [`CoreError::Validation`](crate::error::CoreError::Validation) when any of them is
    /// malformed.
    pub fn from_columns(
        filter_rules_json: &str,
        group_by: Option<&str>,
        sort_by: Option<&str>,
        sort_order: SortOrder,
    ) -> CoreResult<Self> {
        Ok(Self {
            rule: PerspectiveRule::from_json_str(filter_rules_json)?,
            group_by: PerspectiveGroupBy::from_column(group_by)?,
            sort_by: PerspectiveSortBy::from_column(sort_by)?,
            sort_order,
        })
    }

    /// Decodes a stored [`Perspective`] row.
    pub fn from_perspective(perspective: &Perspective) -> CoreResult<Self> {
        Self::from_columns(
            &perspective.filter_rules_json,
            perspective.group_by.as_deref(),
            perspective.sort_by.as_deref(),
            perspective.sort_order,
        )
    }

    /// Encodes the rule tree for `perspectives.filter_rules_json` (validating it first).
    pub fn filter_rules_json(&self) -> CoreResult<String> {
        self.rule.to_json_string()
    }

    /// Validates the rule tree (grouping and sorting are always valid once constructed).
    pub fn validate(&self) -> CoreResult<()> {
        self.rule.validate()
    }

    /// Shorthand for [`evaluate_perspective`].
    pub fn evaluate<Tz: TimeZone>(
        &self,
        tasks: &[TaskItemView],
        ctx: &PerspectiveContext<Tz>,
    ) -> CoreResult<PerspectiveResult> {
        evaluate_perspective(self, tasks, ctx)
    }

    /// The ready-made `今天可做` perspective (see section 10 of the module docs).
    pub fn doable_today() -> Self {
        Self {
            rule: PerspectiveRule::All(doable_today_conditions()),
            group_by: PerspectiveGroupBy::Due,
            sort_by: PerspectiveSortBy::Due,
            sort_order: SortOrder::Asc,
        }
    }

    /// `今天可做` limited to tasks estimated at `max_minutes` or less.
    pub fn doable_today_within(max_minutes: u32) -> Self {
        let mut conditions = doable_today_conditions();
        conditions.push(PerspectiveRule::Estimate(EstimateCondition::AtMost(
            max_minutes,
        )));
        Self {
            rule: PerspectiveRule::All(conditions),
            ..Self::doable_today()
        }
    }
}

fn doable_today_conditions() -> Vec<PerspectiveRule> {
    vec![
        PerspectiveRule::Status(StatusCondition::Available),
        PerspectiveRule::any([
            PerspectiveRule::date(TaskDateField::Due, DateCondition::Overdue),
            PerspectiveRule::date(TaskDateField::Due, DateCondition::Today),
            PerspectiveRule::date(TaskDateField::Defer, DateCondition::Today),
            PerspectiveRule::Flagged(true),
        ]),
    ]
}

/// Clock and calendar snapshot a perspective is evaluated against.
///
/// `Tz` converts UTC audit timestamps (completion, creation, modification) into local calendar
/// dates. The app passes `chrono::Local`; tests pass a `FixedOffset` so results never depend on
/// the machine running them.
#[derive(Debug, Clone)]
pub struct PerspectiveContext<Tz: TimeZone> {
    /// Local wall-clock "now"; `now_local.date()` is "today".
    pub now_local: NaiveDateTime,
    /// Time zone used to read UTC timestamps as local dates.
    pub time_zone: Tz,
    /// Due-soon window in days for the `due_soon` condition (`settings.due_soon_days`).
    pub due_soon_days: u32,
}

impl<Tz: TimeZone> PerspectiveContext<Tz> {
    /// Context at `now_local` with the default due-soon window ([`DEFAULT_DUE_SOON_DAYS`]).
    pub fn new(now_local: NaiveDateTime, time_zone: Tz) -> Self {
        Self {
            now_local,
            time_zone,
            due_soon_days: DEFAULT_DUE_SOON_DAYS,
        }
    }

    /// Context whose `now_local` is `now_utc` read in `time_zone`, matching how the app derives
    /// its local clock.
    pub fn from_utc(now_utc: DateTime<Utc>, time_zone: Tz) -> Self {
        let now_local = now_utc.with_timezone(&time_zone).naive_local();
        Self::new(now_local, time_zone)
    }

    /// Overrides the due-soon window used by the `due_soon` condition.
    pub fn with_due_soon_days(mut self, due_soon_days: u32) -> Self {
        self.due_soon_days = due_soon_days;
        self
    }

    /// Local calendar date of `now_local`.
    pub fn today(&self) -> NaiveDate {
        self.now_local.date()
    }
}

/// Ordered output of a perspective evaluation. Tasks are referenced by their index in the
/// evaluated slice rather than cloned.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PerspectiveResult {
    /// Every matching task exactly once, in sort order.
    pub matches: Vec<usize>,
    /// Non-empty groups in display order (a task may appear in several tag groups).
    pub groups: Vec<PerspectiveGroup>,
}

impl PerspectiveResult {
    /// Number of distinct matching tasks.
    pub fn len(&self) -> usize {
        self.matches.len()
    }

    /// `true` when no task matched.
    pub fn is_empty(&self) -> bool {
        self.matches.is_empty()
    }
}

/// Filters, sorts, and groups `tasks` according to `spec` at the context's clock.
///
/// Runs in `O(n * rule size + m log m)` for `n` tasks and `m` matches with no per-task
/// allocation except for title sorting, so it is cheap enough to rerun over thousands of tasks
/// on every view switch. Fails only when the rule tree is invalid.
pub fn evaluate_perspective<Tz: TimeZone>(
    spec: &PerspectiveSpec,
    tasks: &[TaskItemView],
    ctx: &PerspectiveContext<Tz>,
) -> CoreResult<PerspectiveResult> {
    spec.rule.validate()?;
    let evaluator = eval::Evaluator::new(ctx);
    let mut matches: Vec<usize> = tasks
        .iter()
        .enumerate()
        .filter(|(_, view)| view.task.deleted_at.is_none() && evaluator.matches(&spec.rule, view))
        .map(|(index, _)| index)
        .collect();
    layout::sort_matches(&mut matches, tasks, spec.sort_by, spec.sort_order);
    let groups = layout::group_matches(&matches, tasks, spec.group_by, ctx.today());
    Ok(PerspectiveResult { matches, groups })
}
