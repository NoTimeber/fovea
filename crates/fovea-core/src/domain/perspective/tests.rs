//! Specification tests for the perspective engine. Each section mirrors a section of the
//! module docs in `perspective.rs`.

use std::time::Instant;

use chrono::{FixedOffset, NaiveDate, NaiveDateTime, TimeDelta, TimeZone, Utc};
use uuid::Uuid;

use super::*;
use crate::domain::models::{
    OrderMode, Perspective, ProjectStatus, SortOrder, Tag, TagStatus, Task, TaskItemView,
};
use crate::domain::state::{
    BlockReason, EffectiveTaskAttributes, TaskAvailability, TaskUrgency, TaskViewFilter,
};
use crate::domain::time::{FloatingLocalDateTime, UtcTimestamp};
use crate::error::CoreError;

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn date(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

fn local(y: i32, m: u32, d: u32, h: u32, min: u32) -> NaiveDateTime {
    date(y, m, d).and_hms_opt(h, min, 0).unwrap()
}

fn floating(raw: &str) -> FloatingLocalDateTime {
    FloatingLocalDateTime::parse_datetime(raw).unwrap()
}

fn utc(raw: &str) -> UtcTimestamp {
    UtcTimestamp::parse(raw).unwrap()
}

fn plus8() -> FixedOffset {
    FixedOffset::east_opt(8 * 3600).unwrap()
}

/// Fixed clock used by almost every test: Friday 2026-12-04 15:30 local time, UTC+08:00,
/// default due-soon window of 2 days.
fn ctx() -> PerspectiveContext<FixedOffset> {
    PerspectiveContext::new(local(2026, 12, 4, 15, 30), plus8())
}

fn tag(n: u128, title: &str, sort_key: &str) -> Tag {
    let stamp = utc("2026-11-01T00:00:00.000Z");
    Tag {
        id: Uuid::from_u128(n),
        title: title.to_string(),
        sort_key: sort_key.to_string(),
        parent_tag_id: None,
        status: TagStatus::Active,
        children_mutually_exclusive: false,
        created_at: stamp.clone(),
        modified_at: stamp,
        deleted_at: None,
    }
}

/// An open, available Inbox task with no dates, flag, estimate, or tags.
fn task(title: &str) -> TaskItemView {
    let stamp = utc("2026-11-01T00:00:00.000Z");
    TaskItemView {
        task: Task {
            id: Uuid::new_v4(),
            title: title.to_string(),
            note: None,
            project_id: None,
            parent_task_id: None,
            order_mode: OrderMode::Parallel,
            sort_key: "a0".to_string(),
            defer_at: None,
            planned_at: None,
            due_at: None,
            flagged: false,
            estimated_minutes: None,
            repeat_rule: None,
            notification_offsets_json: None,
            completed_at: None,
            dropped_at: None,
            created_at: stamp.clone(),
            modified_at: stamp,
            deleted_at: None,
        },
        project_title: None,
        project_type: None,
        project_status: None,
        has_closed_ancestor: false,
        tags: Vec::new(),
        effective: EffectiveTaskAttributes::default(),
        due_soon_days: 2,
        availability: TaskAvailability::Available,
        block_reason: None,
        is_next_action: false,
        subtask_count: 0,
        completed_subtask_count: 0,
        depth: 0,
    }
}

/// Builder helpers that keep the hydrated fields consistent with each other.
trait Build: Sized {
    fn due(self, raw: &str) -> Self;
    fn inherited_due(self, raw: &str) -> Self;
    fn defer(self, raw: &str) -> Self;
    fn inherited_defer(self, raw: &str) -> Self;
    fn flag(self) -> Self;
    fn inherited_flag(self) -> Self;
    fn est(self, minutes: u32) -> Self;
    fn tagged(self, tags: &[&Tag]) -> Self;
    fn in_project(self, id: Uuid, title: &str) -> Self;
    fn project_status(self, status: ProjectStatus) -> Self;
    fn next(self) -> Self;
    fn blocked(self, reason: BlockReason) -> Self;
    fn closed_ancestor(self) -> Self;
    fn completed_at(self, raw: &str) -> Self;
    fn dropped_at(self, raw: &str) -> Self;
    fn created(self, raw: &str) -> Self;
    fn modified(self, raw: &str) -> Self;
    fn deleted(self) -> Self;
}

impl Build for TaskItemView {
    fn due(mut self, raw: &str) -> Self {
        self.task.due_at = Some(floating(raw));
        self.effective.effective_due_at = Some(floating(raw));
        self
    }

    fn inherited_due(mut self, raw: &str) -> Self {
        self.effective.effective_due_at = Some(floating(raw));
        self.effective.due_inherited = true;
        self
    }

    fn defer(mut self, raw: &str) -> Self {
        self.task.defer_at = Some(floating(raw));
        self.effective.effective_defer_at = Some(floating(raw));
        self
    }

    fn inherited_defer(mut self, raw: &str) -> Self {
        self.effective.effective_defer_at = Some(floating(raw));
        self
    }

    fn flag(mut self) -> Self {
        self.task.flagged = true;
        self.effective.own_flagged = true;
        self.effective.effective_flagged = true;
        self
    }

    fn inherited_flag(mut self) -> Self {
        self.effective.inherited_flagged = true;
        self.effective.effective_flagged = true;
        self
    }

    fn est(mut self, minutes: u32) -> Self {
        self.task.estimated_minutes = Some(minutes);
        self
    }

    fn tagged(mut self, tags: &[&Tag]) -> Self {
        self.tags = tags.iter().map(|tag| (*tag).clone()).collect();
        self
    }

    fn in_project(mut self, id: Uuid, title: &str) -> Self {
        self.task.project_id = Some(id);
        self.project_title = Some(title.to_string());
        self.project_status = Some(ProjectStatus::Active);
        self
    }

    fn project_status(mut self, status: ProjectStatus) -> Self {
        self.project_status = Some(status);
        self
    }

    fn next(mut self) -> Self {
        self.is_next_action = true;
        self
    }

    fn blocked(mut self, reason: BlockReason) -> Self {
        self.availability = TaskAvailability::Blocked;
        self.block_reason = Some(reason);
        self.is_next_action = false;
        self
    }

    fn closed_ancestor(mut self) -> Self {
        self.has_closed_ancestor = true;
        self.blocked(BlockReason::AncestorClosed)
    }

    fn completed_at(mut self, raw: &str) -> Self {
        self.task.completed_at = Some(utc(raw));
        self.availability = TaskAvailability::Completed;
        self.is_next_action = false;
        self
    }

    fn dropped_at(mut self, raw: &str) -> Self {
        self.task.dropped_at = Some(utc(raw));
        self.availability = TaskAvailability::Dropped;
        self.is_next_action = false;
        self
    }

    fn created(mut self, raw: &str) -> Self {
        self.task.created_at = utc(raw);
        self
    }

    fn modified(mut self, raw: &str) -> Self {
        self.task.modified_at = utc(raw);
        self
    }

    fn deleted(mut self) -> Self {
        self.task.deleted_at = Some(utc("2026-12-02T00:00:00.000Z"));
        self
    }
}

fn run(spec: &PerspectiveSpec, tasks: &[TaskItemView]) -> PerspectiveResult {
    evaluate_perspective(spec, tasks, &ctx()).unwrap()
}

fn titles<'a>(indices: &[usize], tasks: &'a [TaskItemView]) -> Vec<&'a str> {
    indices
        .iter()
        .map(|&index| tasks[index].task.title.as_str())
        .collect()
}

/// Titles of the tasks matching `rule`, in input order.
fn matching(rule: PerspectiveRule, tasks: &[TaskItemView]) -> Vec<&str> {
    matching_at(rule, tasks, &ctx())
}

fn matching_at<'a, Tz: TimeZone>(
    rule: PerspectiveRule,
    tasks: &'a [TaskItemView],
    ctx: &PerspectiveContext<Tz>,
) -> Vec<&'a str> {
    let result = evaluate_perspective(&PerspectiveSpec::new(rule), tasks, ctx).unwrap();
    titles(&result.matches, tasks)
}

fn validation_message(err: CoreError) -> String {
    match err {
        CoreError::Validation(message) => message,
        other => panic!("expected CoreError::Validation, got {other:?}"),
    }
}

fn parse_error(raw: &str) -> String {
    validation_message(PerspectiveRule::from_json_str(raw).unwrap_err())
}

/// Wraps a rule node in a version-1 document.
fn doc(rule_json: &str) -> String {
    format!(r#"{{"version":1,"rule":{rule_json}}}"#)
}

fn due(condition: DateCondition) -> PerspectiveRule {
    PerspectiveRule::date(TaskDateField::Due, condition)
}

fn field(field: TaskDateField, condition: DateCondition) -> PerspectiveRule {
    PerspectiveRule::date(field, condition)
}

fn flagged() -> PerspectiveRule {
    PerspectiveRule::Flagged(true)
}

fn has_estimate() -> PerspectiveRule {
    PerspectiveRule::negate(PerspectiveRule::Estimate(EstimateCondition::Missing))
}

// ---------------------------------------------------------------------------
// 1. Rule tree
// ---------------------------------------------------------------------------

#[test]
fn empty_all_matches_every_task_and_empty_any_matches_none() {
    let tasks = [
        task("plain"),
        task("flagged").flag(),
        task("done").completed_at("2026-12-01T00:00:00.000Z"),
    ];
    let everything = ["plain", "flagged", "done"];

    assert_eq!(matching(PerspectiveRule::match_all(), &tasks), everything);
    assert_eq!(matching(PerspectiveRule::default(), &tasks), everything);
    assert_eq!(
        matching(PerspectiveRule::All(Vec::new()), &tasks),
        everything
    );
    assert!(matching(PerspectiveRule::Any(Vec::new()), &tasks).is_empty());
    assert!(
        matching(
            PerspectiveRule::negate(PerspectiveRule::match_all()),
            &tasks
        )
        .is_empty()
    );
    assert_eq!(
        matching(
            PerspectiveRule::negate(PerspectiveRule::Any(Vec::new())),
            &tasks
        ),
        everything
    );
}

#[test]
fn all_any_and_not_follow_boolean_algebra() {
    let tasks = [
        task("flag+est").flag().est(10),
        task("flag").flag(),
        task("est").est(10),
        task("neither"),
    ];

    assert_eq!(
        matching(PerspectiveRule::all([flagged(), has_estimate()]), &tasks),
        ["flag+est"]
    );
    assert_eq!(
        matching(PerspectiveRule::any([flagged(), has_estimate()]), &tasks),
        ["flag+est", "flag", "est"]
    );

    // Exclusive or, built only from nesting.
    let xor = PerspectiveRule::any([
        PerspectiveRule::all([flagged(), PerspectiveRule::negate(has_estimate())]),
        PerspectiveRule::all([PerspectiveRule::negate(flagged()), has_estimate()]),
    ]);
    assert_eq!(matching(xor.clone(), &tasks), ["flag", "est"]);
    assert_eq!(
        matching(PerspectiveRule::negate(xor), &tasks),
        ["flag+est", "neither"]
    );

    // De Morgan: NOT (a OR b) == (NOT a) AND (NOT b).
    let not_any = PerspectiveRule::negate(PerspectiveRule::any([flagged(), has_estimate()]));
    let all_not = PerspectiveRule::all([
        PerspectiveRule::negate(flagged()),
        PerspectiveRule::negate(has_estimate()),
    ]);
    assert_eq!(matching(not_any, &tasks), ["neither"]);
    assert_eq!(matching(all_not, &tasks), ["neither"]);

    // Single-child groups and double negation are transparent.
    let only_flagged = ["flag+est", "flag"];
    assert_eq!(
        matching(PerspectiveRule::all([flagged()]), &tasks),
        only_flagged
    );
    assert_eq!(
        matching(PerspectiveRule::any([flagged()]), &tasks),
        only_flagged
    );
    assert_eq!(
        matching(
            PerspectiveRule::negate(PerspectiveRule::negate(flagged())),
            &tasks
        ),
        only_flagged
    );
}

fn nested_nots(depth: usize) -> PerspectiveRule {
    let mut rule = flagged();
    for _ in 1..depth {
        rule = PerspectiveRule::negate(rule);
    }
    rule
}

fn nested_alls(depth: usize) -> PerspectiveRule {
    let mut rule = flagged();
    for _ in 1..depth {
        rule = PerspectiveRule::All(vec![rule]);
    }
    rule
}

#[test]
fn depth_limit_accepts_the_maximum_and_rejects_one_level_more() {
    let tasks = [task("flagged").flag(), task("plain")];
    let builders: [fn(usize) -> PerspectiveRule; 2] = [nested_nots, nested_alls];

    for build in builders {
        let deepest = build(MAX_PERSPECTIVE_RULE_DEPTH);
        deepest.validate().unwrap();
        let json = deepest.to_json_string().unwrap();
        assert_eq!(PerspectiveRule::from_json_str(&json).unwrap(), deepest);
        evaluate_perspective(&PerspectiveSpec::new(deepest), &tasks, &ctx()).unwrap();

        let too_deep = build(MAX_PERSPECTIVE_RULE_DEPTH + 1);
        let message = validation_message(too_deep.validate().unwrap_err());
        assert!(message.contains("maximum depth of 16"), "{message}");
        assert!(matches!(
            evaluate_perspective(&PerspectiveSpec::new(too_deep.clone()), &tasks, &ctx()),
            Err(CoreError::Validation(_))
        ));
        assert!(matches!(
            too_deep.to_json_string(),
            Err(CoreError::Validation(_))
        ));
    }

    // MAX - 1 negations around `flagged`: odd count inverts the leaf.
    let expected: &[&str] = if (MAX_PERSPECTIVE_RULE_DEPTH - 1) % 2 == 1 {
        &["plain"]
    } else {
        &["flagged"]
    };
    assert_eq!(
        matching(nested_nots(MAX_PERSPECTIVE_RULE_DEPTH), &tasks),
        expected
    );
}

#[test]
fn json_depth_limit_matches_the_rust_limit() {
    let leaf = r#"{"kind":"flagged","is":true}"#;
    let wrap = |levels: usize| {
        format!(
            "{}{}{}",
            r#"{"kind":"not","rule":"#.repeat(levels),
            leaf,
            "}".repeat(levels)
        )
    };

    let deepest = wrap(MAX_PERSPECTIVE_RULE_DEPTH - 1);
    assert_eq!(
        PerspectiveRule::from_json_str(&doc(&deepest)).unwrap(),
        nested_nots(MAX_PERSPECTIVE_RULE_DEPTH)
    );

    let message = parse_error(&doc(&wrap(MAX_PERSPECTIVE_RULE_DEPTH)));
    assert!(message.contains("maximum depth of 16"), "{message}");
    assert!(
        message.contains(&format!("$.rule{}", ".rule".repeat(16))),
        "{message}"
    );
}

#[test]
fn pathologically_deep_input_is_rejected_without_exhausting_the_stack() {
    assert!(matches!(
        nested_nots(1_000).validate(),
        Err(CoreError::Validation(_))
    ));
    assert!(matches!(
        evaluate_perspective(&PerspectiveSpec::new(nested_alls(1_000)), &[], &ctx()),
        Err(CoreError::Validation(_))
    ));

    // Far beyond serde_json's own recursion limit: still a clean validation error (from
    // serde_json's limit, or from ours should that limit ever be lifted).
    let json = format!(
        "{}{}{}",
        r#"{"kind":"not","rule":"#.repeat(5_000),
        r#"{"kind":"flagged","is":true}"#,
        "}".repeat(5_000)
    );
    let message = parse_error(&doc(&json));
    assert!(
        message.contains("not valid JSON") || message.contains("maximum depth"),
        "{message}"
    );
}

#[test]
fn soft_deleted_tasks_never_match() {
    let tasks = [task("live"), task("deleted").deleted().flag()];
    assert_eq!(matching(PerspectiveRule::match_all(), &tasks), ["live"]);
    assert!(matching(flagged(), &tasks).is_empty());
    assert_eq!(
        matching(
            PerspectiveRule::negate(PerspectiveRule::Any(Vec::new())),
            &tasks
        ),
        ["live"]
    );
}

// ---------------------------------------------------------------------------
// 2. Status
// ---------------------------------------------------------------------------

#[test]
fn status_conditions_mirror_the_built_in_view_filters() {
    let project = Uuid::from_u128(0x77);
    let tasks = [
        task("next").next(),
        task("available"),
        task("deferred")
            .defer("2026-12-05T00:00")
            .blocked(BlockReason::Deferred),
        // Inconsistent on purpose: a stale next-action bit must not beat availability.
        task("stale next")
            .blocked(BlockReason::SequentialOrder)
            .next(),
        task("project closed")
            .in_project(project, "旧项目")
            .project_status(ProjectStatus::Completed)
            .blocked(BlockReason::ProjectClosed),
        task("ancestor closed").closed_ancestor(),
        task("done").completed_at("2026-12-03T10:00:00.000Z"),
        task("dropped").dropped_at("2026-12-03T10:00:00.000Z"),
    ];
    let status = |condition| matching(PerspectiveRule::Status(condition), &tasks);

    assert_eq!(status(StatusCondition::Available), ["next", "available"]);
    assert_eq!(status(StatusCondition::NextAction), ["next"]);
    assert_eq!(
        status(StatusCondition::Blocked),
        [
            "deferred",
            "stale next",
            "project closed",
            "ancestor closed"
        ]
    );
    assert_eq!(
        status(StatusCondition::Remaining),
        ["next", "available", "deferred", "stale next"]
    );
    assert_eq!(status(StatusCondition::Completed), ["done"]);
    assert_eq!(status(StatusCondition::Dropped), ["dropped"]);

    for (filter, condition) in [
        (TaskViewFilter::NextOnly, StatusCondition::NextAction),
        (TaskViewFilter::AvailableOnly, StatusCondition::Available),
        (TaskViewFilter::Remaining, StatusCondition::Remaining),
    ] {
        let expected: Vec<&str> = tasks
            .iter()
            .filter(|v| filter.matches(v.availability, v.is_next_action, v.is_effectively_closed()))
            .map(|v| v.task.title.as_str())
            .collect();
        assert_eq!(status(condition), expected, "{filter:?}");
    }
}

// ---------------------------------------------------------------------------
// 3. Tags and project
// ---------------------------------------------------------------------------

#[test]
fn tag_conditions_cover_any_all_none_untagged_and_empty_sets() {
    let work = tag(1, "工作", "a0");
    let home = tag(2, "家", "a1");
    let phone = tag(3, "电话", "a2");
    let gone = Uuid::from_u128(99);
    let tasks = [
        task("work+home").tagged(&[&work, &home]),
        task("work").tagged(&[&work]),
        task("phone").tagged(&[&phone]),
        task("untagged"),
    ];
    let tags = |condition| matching(PerspectiveRule::Tags(condition), &tasks);
    let all = ["work+home", "work", "phone", "untagged"];

    assert_eq!(
        tags(TagCondition::AnyOf(vec![work.id])),
        ["work+home", "work"]
    );
    assert_eq!(
        tags(TagCondition::AnyOf(vec![work.id, phone.id])),
        ["work+home", "work", "phone"]
    );
    assert_eq!(
        tags(TagCondition::AnyOf(vec![work.id, work.id])),
        ["work+home", "work"]
    );
    assert!(tags(TagCondition::AnyOf(vec![gone])).is_empty());
    assert!(tags(TagCondition::AnyOf(Vec::new())).is_empty());

    assert_eq!(
        tags(TagCondition::AllOf(vec![work.id, home.id])),
        ["work+home"]
    );
    assert_eq!(
        tags(TagCondition::AllOf(vec![work.id])),
        ["work+home", "work"]
    );
    assert!(tags(TagCondition::AllOf(vec![work.id, gone])).is_empty());
    assert_eq!(tags(TagCondition::AllOf(Vec::new())), all);

    assert_eq!(
        tags(TagCondition::NoneOf(vec![work.id])),
        ["phone", "untagged"]
    );
    assert_eq!(tags(TagCondition::NoneOf(vec![gone])), all);
    assert_eq!(tags(TagCondition::NoneOf(Vec::new())), all);

    assert_eq!(tags(TagCondition::Untagged), ["untagged"]);
}

#[test]
fn project_conditions_cover_any_of_inbox_and_empty_sets() {
    let alpha = Uuid::from_u128(0xA1);
    let beta = Uuid::from_u128(0xB2);
    let tasks = [
        task("inbox"),
        task("alpha 1").in_project(alpha, "Alpha"),
        task("alpha 2").in_project(alpha, "Alpha"),
        task("beta").in_project(beta, "Beta"),
    ];
    let project = |condition| matching(PerspectiveRule::Project(condition), &tasks);

    assert_eq!(
        project(ProjectCondition::AnyOf(vec![alpha])),
        ["alpha 1", "alpha 2"]
    );
    assert_eq!(
        project(ProjectCondition::AnyOf(vec![alpha, beta])),
        ["alpha 1", "alpha 2", "beta"]
    );
    assert!(project(ProjectCondition::AnyOf(Vec::new())).is_empty());
    assert_eq!(project(ProjectCondition::Inbox), ["inbox"]);
    assert_eq!(
        matching(
            PerspectiveRule::negate(PerspectiveRule::Project(ProjectCondition::Inbox)),
            &tasks
        ),
        ["alpha 1", "alpha 2", "beta"]
    );
}

// ---------------------------------------------------------------------------
// 4. Flag
// ---------------------------------------------------------------------------

#[test]
fn flag_condition_uses_the_effective_flag() {
    let tasks = [
        task("own").flag(),
        task("inherited").inherited_flag(),
        task("plain"),
    ];
    assert_eq!(matching(flagged(), &tasks), ["own", "inherited"]);
    assert_eq!(matching(PerspectiveRule::Flagged(false), &tasks), ["plain"]);
}

// ---------------------------------------------------------------------------
// 5. Estimated duration
// ---------------------------------------------------------------------------

#[test]
fn estimate_conditions_are_inclusive_and_never_match_missing_estimates() {
    let tasks = [
        task("0").est(0),
        task("15").est(15),
        task("30").est(30),
        task("31").est(31),
        task("60").est(60),
        task("none"),
    ];
    let estimate = |condition| matching(PerspectiveRule::Estimate(condition), &tasks);

    assert_eq!(estimate(EstimateCondition::AtMost(30)), ["0", "15", "30"]);
    assert_eq!(estimate(EstimateCondition::AtLeast(30)), ["30", "31", "60"]);
    assert_eq!(
        estimate(EstimateCondition::Between { min: 15, max: 30 }),
        ["15", "30"]
    );
    assert_eq!(
        estimate(EstimateCondition::Between { min: 30, max: 30 }),
        ["30"]
    );
    assert_eq!(estimate(EstimateCondition::Missing), ["none"]);
    assert_eq!(
        estimate(EstimateCondition::AtMost(u32::MAX)),
        ["0", "15", "30", "31", "60"]
    );
    assert_eq!(
        estimate(EstimateCondition::AtLeast(0)),
        ["0", "15", "30", "31", "60"]
    );

    let message = validation_message(
        PerspectiveRule::Estimate(EstimateCondition::Between { min: 60, max: 30 })
            .validate()
            .unwrap_err(),
    );
    assert!(
        message.contains("min 60 is greater than max 30"),
        "{message}"
    );
}

// ---------------------------------------------------------------------------
// 6. Dates
// ---------------------------------------------------------------------------

#[test]
fn absolute_date_conditions_compare_calendar_days_only() {
    let tasks = [
        task("10th date-only").due("2026-12-10T23:59"),
        task("10th 09:00").due("2026-12-10T09:00"),
        task("9th").due("2026-12-09T23:59"),
        task("11th midnight").due("2026-12-11T00:00"),
        task("no due"),
    ];
    let tenth = date(2026, 12, 10);

    assert_eq!(matching(due(DateCondition::Before(tenth)), &tasks), ["9th"]);
    assert_eq!(
        matching(due(DateCondition::On(tenth)), &tasks),
        ["10th date-only", "10th 09:00"]
    );
    assert_eq!(
        matching(due(DateCondition::After(tenth)), &tasks),
        ["11th midnight"]
    );
    assert_eq!(
        matching(
            due(DateCondition::Between {
                start: tenth,
                end: date(2026, 12, 11)
            }),
            &tasks
        ),
        ["10th date-only", "10th 09:00", "11th midnight"]
    );
    assert_eq!(
        matching(
            due(DateCondition::Between {
                start: tenth,
                end: tenth
            }),
            &tasks
        ),
        ["10th date-only", "10th 09:00"]
    );
    assert_eq!(
        matching(due(DateCondition::Exists), &tasks),
        ["10th date-only", "10th 09:00", "9th", "11th midnight"]
    );
    assert_eq!(matching(due(DateCondition::Missing), &tasks), ["no due"]);
    // A task without a value only ever matches `missing`.
    assert_eq!(
        matching(
            PerspectiveRule::negate(due(DateCondition::Before(date(9999, 12, 31)))),
            &tasks
        ),
        ["no due"]
    );
}

#[test]
fn due_and_defer_conditions_read_effective_inherited_values() {
    let tasks = [
        // Own due is the 20th, but the project's earlier due on the 8th wins.
        task("inherits earlier due")
            .due("2026-12-20T23:59")
            .inherited_due("2026-12-08T23:59"),
        // No own defer, but the parent task defers until the 6th.
        task("inherits defer").inherited_defer("2026-12-06T00:00"),
    ];

    assert_eq!(
        matching(due(DateCondition::On(date(2026, 12, 8))), &tasks),
        ["inherits earlier due"]
    );
    assert!(matching(due(DateCondition::On(date(2026, 12, 20))), &tasks).is_empty());
    assert_eq!(
        matching(
            field(TaskDateField::Defer, DateCondition::On(date(2026, 12, 6))),
            &tasks
        ),
        ["inherits defer"]
    );
    assert_eq!(
        matching(field(TaskDateField::Defer, DateCondition::Missing), &tasks),
        ["inherits earlier due"]
    );
}

#[test]
fn today_covers_local_midnight_to_midnight() {
    let tasks = [
        task("yesterday 23:59").due("2026-12-03T23:59"),
        task("today 00:00").due("2026-12-04T00:00"),
        task("today 09:00 (passed)").due("2026-12-04T09:00"),
        task("today 23:59").due("2026-12-04T23:59"),
        task("tomorrow 00:00").due("2026-12-05T00:00"),
    ];
    assert_eq!(
        matching(due(DateCondition::Today), &tasks),
        ["today 00:00", "today 09:00 (passed)", "today 23:59"]
    );
    assert_eq!(
        matching(due(DateCondition::NextDays(0)), &tasks),
        matching(due(DateCondition::Today), &tasks)
    );
    assert_eq!(
        matching(due(DateCondition::LastDays(0)), &tasks),
        matching(due(DateCondition::Today), &tasks)
    );
}

#[test]
fn next_days_runs_from_today_through_today_plus_n_inclusive() {
    let tasks = [
        task("yesterday").due("2026-12-03T23:59"),
        task("today passed").due("2026-12-04T09:00"),
        task("today+3 last minute").due("2026-12-07T23:59"),
        task("today+4 first minute").due("2026-12-08T00:00"),
        task("none"),
    ];
    assert_eq!(
        matching(due(DateCondition::NextDays(3)), &tasks),
        ["today passed", "today+3 last minute"]
    );
    assert_eq!(
        matching(due(DateCondition::NextDays(4)), &tasks),
        [
            "today passed",
            "today+3 last minute",
            "today+4 first minute"
        ]
    );
}

#[test]
fn last_days_runs_from_today_minus_n_through_today_inclusive() {
    let tasks = [
        task("today-8 last minute").due("2026-11-26T23:59"),
        task("today-7 first minute").due("2026-11-27T00:00"),
        task("today late").due("2026-12-04T23:59"),
        task("tomorrow").due("2026-12-05T00:00"),
    ];
    assert_eq!(
        matching(due(DateCondition::LastDays(7)), &tasks),
        ["today-7 first minute", "today late"]
    );
}

#[test]
fn overdue_compares_the_due_instant_and_excludes_closed_tasks() {
    let project = Uuid::from_u128(0x55);
    let tasks = [
        task("a minute ago").due("2026-12-04T15:29"),
        task("right now").due("2026-12-04T15:30"),
        task("tonight (date-only)").due("2026-12-04T23:59"),
        task("yesterday").due("2026-12-03T23:59"),
        task("blocked but late")
            .due("2026-12-01T23:59")
            .blocked(BlockReason::ProjectOnHold),
        task("completed late")
            .due("2026-12-01T23:59")
            .completed_at("2026-12-02T00:00:00.000Z"),
        task("dropped late")
            .due("2026-12-01T23:59")
            .dropped_at("2026-12-02T00:00:00.000Z"),
        task("closed project late")
            .due("2026-12-01T23:59")
            .in_project(project, "已放弃项目")
            .project_status(ProjectStatus::Dropped)
            .blocked(BlockReason::ProjectClosed),
        task("closed ancestor late")
            .due("2026-12-01T23:59")
            .closed_ancestor(),
        task("no due"),
    ];
    let overdue = matching(due(DateCondition::Overdue), &tasks);
    assert_eq!(overdue, ["a minute ago", "yesterday", "blocked but late"]);

    // Identical to the urgency overlay used by every list.
    let by_urgency: Vec<&str> = tasks
        .iter()
        .filter(|v| v.urgency_with_threshold(ctx().now_local, 2) == TaskUrgency::Overdue)
        .map(|v| v.task.title.as_str())
        .collect();
    assert_eq!(overdue, by_urgency);

    // Thirty seconds past 15:30 the 15:30 due is strictly in the past.
    let later =
        PerspectiveContext::new(date(2026, 12, 4).and_hms_opt(15, 30, 30).unwrap(), plus8());
    assert_eq!(
        matching_at(due(DateCondition::Overdue), &tasks, &later),
        ["a minute ago", "right now", "yesterday", "blocked but late"]
    );
}

#[test]
fn due_soon_uses_the_context_window_on_the_due_instant() {
    let tasks = [
        task("now").due("2026-12-04T15:30"),
        task("window end").due("2026-12-06T15:30"),
        task("just after window").due("2026-12-06T15:31"),
        task("day after tomorrow (date-only)").due("2026-12-06T23:59"),
        task("overdue").due("2026-12-04T15:29"),
        task("completed tomorrow")
            .due("2026-12-05T10:00")
            .completed_at("2026-12-04T01:00:00.000Z"),
        task("in ten days").due("2026-12-14T09:00"),
    ];

    assert_eq!(
        matching(due(DateCondition::DueSoon), &tasks),
        ["now", "window end"]
    );
    assert!(
        matching_at(
            due(DateCondition::DueSoon),
            &tasks,
            &ctx().with_due_soon_days(0)
        )
        .is_empty()
    );
    assert_eq!(
        matching_at(
            due(DateCondition::DueSoon),
            &tasks,
            &ctx().with_due_soon_days(7)
        ),
        [
            "now",
            "window end",
            "just after window",
            "day after tomorrow (date-only)"
        ]
    );
}

#[test]
fn completion_dates_are_read_in_the_context_time_zone() {
    let tasks = [
        // 16:30 UTC on the 3rd is 00:30 on the 4th in UTC+08:00.
        task("just after local midnight").completed_at("2026-12-03T16:30:00.000Z"),
        // 15:59 UTC on the 3rd is 23:59 on the 3rd in UTC+08:00.
        task("late last night").completed_at("2026-12-03T15:59:00.000Z"),
        task("open"),
    ];
    let completed = |condition| field(TaskDateField::Completed, condition);

    assert_eq!(
        matching(completed(DateCondition::Today), &tasks),
        ["just after local midnight"]
    );
    assert_eq!(
        matching(completed(DateCondition::On(date(2026, 12, 3))), &tasks),
        ["late last night"]
    );
    assert_eq!(
        matching(completed(DateCondition::LastDays(1)), &tasks),
        ["just after local midnight", "late last night"]
    );
    assert_eq!(
        matching(completed(DateCondition::Missing), &tasks),
        ["open"]
    );

    // Read in UTC, both completions fall on the 3rd, so neither is "today".
    let in_utc = PerspectiveContext::new(local(2026, 12, 4, 15, 30), Utc);
    assert!(matching_at(completed(DateCondition::Today), &tasks, &in_utc).is_empty());
    assert_eq!(
        matching_at(
            completed(DateCondition::On(date(2026, 12, 3))),
            &tasks,
            &in_utc
        ),
        ["just after local midnight", "late last night"]
    );
}

#[test]
fn created_and_modified_dates_use_local_calendar_days() {
    let tasks = [
        task("old")
            .created("2026-11-20T00:00:00.000Z")
            .modified("2026-12-04T01:00:00.000Z"),
        task("window start")
            .created("2026-11-26T16:00:00.000Z")
            .modified("2026-11-26T16:00:00.000Z"),
        task("just before window")
            .created("2026-11-26T15:59:00.000Z")
            .modified("2026-11-26T15:59:00.000Z"),
    ];
    let created = |condition| field(TaskDateField::Created, condition);
    let modified = |condition| field(TaskDateField::Modified, condition);

    // today - 7 = 2026-11-27; 16:00 UTC on the 26th is 00:00 on the 27th in UTC+08:00.
    assert_eq!(
        matching(created(DateCondition::LastDays(7)), &tasks),
        ["window start"]
    );
    assert_eq!(
        matching(created(DateCondition::Before(date(2026, 11, 21))), &tasks),
        ["old"]
    );
    assert_eq!(matching(modified(DateCondition::Today), &tasks), ["old"]);
    assert_eq!(matching(created(DateCondition::Exists), &tasks).len(), 3);
    assert!(matching(created(DateCondition::Missing), &tasks).is_empty());
}

#[test]
fn date_condition_validation_rejects_impossible_rules() {
    let message = |rule: PerspectiveRule| validation_message(rule.validate().unwrap_err());

    let overdue_defer = message(field(TaskDateField::Defer, DateCondition::Overdue));
    assert!(
        overdue_defer.contains("'overdue' only applies to the due date, not 'defer'"),
        "{overdue_defer}"
    );
    let soon_completed = message(field(TaskDateField::Completed, DateCondition::DueSoon));
    assert!(
        soon_completed.contains("'due_soon' only applies"),
        "{soon_completed}"
    );

    due(DateCondition::NextDays(MAX_PERSPECTIVE_RELATIVE_DAYS))
        .validate()
        .unwrap();
    let too_far = message(due(DateCondition::NextDays(
        MAX_PERSPECTIVE_RELATIVE_DAYS + 1,
    )));
    assert!(too_far.contains("at most 36500"), "{too_far}");
    assert!(matches!(
        due(DateCondition::LastDays(MAX_PERSPECTIVE_RELATIVE_DAYS + 1)).validate(),
        Err(CoreError::Validation(_))
    ));

    let reversed = message(due(DateCondition::Between {
        start: date(2026, 12, 11),
        end: date(2026, 12, 10),
    }));
    assert!(
        reversed.contains("start 2026-12-11 is after end 2026-12-10"),
        "{reversed}"
    );

    let out_of_range = message(due(DateCondition::Before(date(10_000, 1, 1))));
    assert!(
        out_of_range.contains("outside the supported range"),
        "{out_of_range}"
    );

    // Errors point at the offending node.
    let nested = message(PerspectiveRule::all([
        flagged(),
        PerspectiveRule::any([PerspectiveRule::Estimate(EstimateCondition::Between {
            min: 9,
            max: 1,
        })]),
    ]));
    assert!(nested.contains("$.rule.rules[1].rules[0]"), "{nested}");
}

#[test]
fn relative_windows_and_buckets_survive_the_ends_of_the_calendar() {
    let utc0 = FixedOffset::east_opt(0).unwrap();
    let tasks = [
        task("last day").due("9999-12-31T23:59"),
        task("first day").due("0000-01-01T00:00"),
    ];
    let max = MAX_PERSPECTIVE_RELATIVE_DAYS;

    let at_end = PerspectiveContext::new(local(9999, 12, 31, 12, 0), utc0);
    assert_eq!(
        matching_at(due(DateCondition::NextDays(max)), &tasks, &at_end),
        ["last day"]
    );
    assert_eq!(
        matching_at(due(DateCondition::LastDays(max)), &tasks, &at_end),
        ["last day"]
    );
    let grouped = evaluate_perspective(
        &PerspectiveSpec {
            group_by: PerspectiveGroupBy::Due,
            ..PerspectiveSpec::default()
        },
        &tasks,
        &at_end,
    )
    .unwrap();
    let keys: Vec<_> = grouped.groups.iter().map(|g| g.key.clone()).collect();
    assert_eq!(
        keys,
        [
            PerspectiveGroupKey::Due(DateBucket::Past),
            PerspectiveGroupKey::Due(DateBucket::Today)
        ]
    );

    let at_start = PerspectiveContext::new(local(0, 1, 1, 12, 0), utc0);
    assert_eq!(
        matching_at(due(DateCondition::LastDays(max)), &tasks, &at_start),
        ["first day"]
    );
    assert_eq!(
        matching_at(due(DateCondition::NextDays(max)), &tasks, &at_start),
        ["first day"]
    );
}

// ---------------------------------------------------------------------------
// 7. JSON encoding
// ---------------------------------------------------------------------------

fn every_variant_rule() -> PerspectiveRule {
    let a = Uuid::from_u128(0xA);
    let b = Uuid::from_u128(0xB);
    let d = date(2026, 12, 31);
    let calendar = [
        DateCondition::Exists,
        DateCondition::Missing,
        DateCondition::Before(d),
        DateCondition::On(d),
        DateCondition::After(d),
        DateCondition::Between {
            start: date(2026, 1, 1),
            end: d,
        },
        DateCondition::Today,
        DateCondition::NextDays(3),
        DateCondition::LastDays(0),
    ];
    PerspectiveRule::all([
        PerspectiveRule::any(
            StatusCondition::ALL
                .iter()
                .copied()
                .map(PerspectiveRule::Status),
        ),
        PerspectiveRule::any([
            PerspectiveRule::Tags(TagCondition::AnyOf(vec![a, b])),
            PerspectiveRule::Tags(TagCondition::AllOf(vec![a])),
            PerspectiveRule::Tags(TagCondition::NoneOf(Vec::new())),
            PerspectiveRule::Tags(TagCondition::Untagged),
        ]),
        PerspectiveRule::negate(PerspectiveRule::any([
            PerspectiveRule::Project(ProjectCondition::AnyOf(vec![b])),
            PerspectiveRule::Project(ProjectCondition::Inbox),
        ])),
        PerspectiveRule::Flagged(true),
        PerspectiveRule::Flagged(false),
        PerspectiveRule::any([
            PerspectiveRule::Estimate(EstimateCondition::AtMost(30)),
            PerspectiveRule::Estimate(EstimateCondition::AtLeast(0)),
            PerspectiveRule::Estimate(EstimateCondition::Between { min: 5, max: 5 }),
            PerspectiveRule::Estimate(EstimateCondition::Missing),
        ]),
        PerspectiveRule::any(
            TaskDateField::ALL
                .iter()
                .flat_map(|&f| calendar.iter().map(move |&c| field(f, c))),
        ),
        PerspectiveRule::any([due(DateCondition::Overdue), due(DateCondition::DueSoon)]),
        PerspectiveRule::All(Vec::new()),
        PerspectiveRule::Any(Vec::new()),
    ])
}

#[test]
fn every_rule_variant_round_trips_through_json_byte_stably() {
    let rule = every_variant_rule();
    let json = rule.to_json_string().unwrap();
    let parsed = PerspectiveRule::from_json_str(&json).unwrap();
    assert_eq!(parsed, rule);
    assert_eq!(parsed.to_json_string().unwrap(), json);
}

#[test]
fn json_encoding_is_versioned_ordered_and_human_readable() {
    let rule = PerspectiveRule::all([
        PerspectiveRule::Status(StatusCondition::Available),
        due(DateCondition::NextDays(3)),
        PerspectiveRule::Estimate(EstimateCondition::AtMost(30)),
        PerspectiveRule::Tags(TagCondition::AnyOf(vec![Uuid::from_u128(1)])),
        field(
            TaskDateField::Defer,
            DateCondition::Between {
                start: date(2026, 12, 1),
                end: date(2026, 12, 31),
            },
        ),
    ]);
    assert_eq!(
        rule.to_json_string().unwrap(),
        concat!(
            r#"{"version":1,"rule":{"kind":"all","rules":["#,
            r#"{"kind":"status","is":"available"},"#,
            r#"{"kind":"date","field":"due","match":"next_days","days":3},"#,
            r#"{"kind":"estimate","match":"at_most","minutes":30},"#,
            r#"{"kind":"tags","match":"any_of","tag_ids":["00000000-0000-0000-0000-000000000001"]},"#,
            r#"{"kind":"date","field":"defer","match":"between","start":"2026-12-01","end":"2026-12-31"}"#,
            r#"]}}"#
        )
    );
}

#[test]
fn hand_written_json_with_any_key_order_parses() {
    let raw = r#"
        {
          "rule": {
            "rules": [
              { "kind": "date", "field": "defer", "match": "between",
                "start": "2026-12-01", "end": "2026-12-31" },
              { "match": "inbox", "kind": "project" },
              { "kind": "not",
                "rule": { "kind": "estimate", "match": "between", "min": 5, "max": 25 } },
              { "kind": "tags", "match": "none_of",
                "tag_ids": ["6F9619FF-8B86-D011-B42D-00CF4FC964FF"] },
              { "kind": "date", "field": "completed", "match": "last_days", "days": 7 }
            ],
            "kind": "any"
          },
          "version": 1
        }"#;
    let expected = PerspectiveRule::any([
        field(
            TaskDateField::Defer,
            DateCondition::Between {
                start: date(2026, 12, 1),
                end: date(2026, 12, 31),
            },
        ),
        PerspectiveRule::Project(ProjectCondition::Inbox),
        PerspectiveRule::negate(PerspectiveRule::Estimate(EstimateCondition::Between {
            min: 5,
            max: 25,
        })),
        PerspectiveRule::Tags(TagCondition::NoneOf(vec![
            Uuid::parse_str("6f9619ff-8b86-d011-b42d-00cf4fc964ff").unwrap(),
        ])),
        field(TaskDateField::Completed, DateCondition::LastDays(7)),
    ]);
    assert_eq!(PerspectiveRule::from_json_str(raw).unwrap(), expected);
    // Re-encoding canonicalizes key order and UUID case.
    assert!(
        expected
            .to_json_string()
            .unwrap()
            .contains("6f9619ff-8b86-d011-b42d-00cf4fc964ff")
    );
}

#[test]
fn malformed_json_is_rejected_with_a_useful_path() {
    let r = doc;
    let cases: Vec<(String, &str)> = vec![
        // Document level.
        (String::new(), "must not be empty"),
        ("  \n\t ".into(), "must not be empty"),
        ("{not json".into(), "not valid JSON"),
        (
            r#"{"version":1,"rule":{"kind":"all","rules":[]}} trailing"#.into(),
            "not valid JSON",
        ),
        (
            "[]".into(),
            "expected perspective rules document object, found array",
        ),
        (
            r#"{"rule":{"kind":"all","rules":[]}}"#.into(),
            "missing required field 'version'",
        ),
        (
            r#"{"version":0,"rule":{"kind":"all","rules":[]}}"#.into(),
            "unsupported perspective rules version 0",
        ),
        (
            r#"{"version":2,"rule":{"kind":"all","rules":[]}}"#.into(),
            "unsupported perspective rules version 2",
        ),
        (
            r#"{"version":"1","rule":{"kind":"all","rules":[]}}"#.into(),
            "$.version: expected a positive integer, found string",
        ),
        (
            r#"{"version":1.0,"rule":{"kind":"all","rules":[]}}"#.into(),
            "expected a positive integer, found number",
        ),
        (r#"{"version":1}"#.into(), "missing required field 'rule'"),
        (
            r#"{"version":1,"rule":{"kind":"all","rules":[]},"title":"x"}"#.into(),
            "unknown field 'title' in perspective rules document",
        ),
        // Node level.
        (
            r(r#""flagged""#),
            "$.rule: expected rule object, found string",
        ),
        (r(r#"{"rules":[]}"#), "missing required field 'kind'"),
        (
            r(r#"{"kind":7}"#),
            "$.rule.kind: 'kind' must be a string, found number",
        ),
        (
            r(r#"{"kind":"colour","is":"red"}"#),
            "unknown condition kind 'colour'",
        ),
        (
            r(r#"{"kind":"ALL","rules":[]}"#),
            "unknown condition kind 'ALL'",
        ),
        (r(r#"{"kind":"all"}"#), "missing required field 'rules'"),
        (
            r(r#"{"kind":"all","rules":{}}"#),
            "$.rule.rules: 'rules' must be an array",
        ),
        (
            r(r#"{"kind":"all","rules":[],"rule":{}}"#),
            "unknown field 'rule' in group",
        ),
        (
            r(r#"{"kind":"not","rule":[]}"#),
            "$.rule.rule: expected rule object, found array",
        ),
        (r(r#"{"kind":"not"}"#), "missing required field 'rule'"),
        // Leaves.
        (
            r(r#"{"kind":"all","rules":[{"kind":"flagged","is":"yes"}]}"#),
            "$.rule.rules[0].is: 'is' must be a boolean, found string",
        ),
        (
            r(r#"{"kind":"flagged","is":true,"colour":"red"}"#),
            "unknown field 'colour' in flagged condition",
        ),
        (
            r(r#"{"kind":"status","is":"waiting"}"#),
            "$.rule.is: invalid perspective status 'waiting'",
        ),
        (
            r(r#"{"kind":"tags","match":"some_of","tag_ids":[]}"#),
            "$.rule.match: unknown tags condition match 'some_of'",
        ),
        (
            r(r#"{"kind":"tags","match":"any_of"}"#),
            "missing required field 'tag_ids'",
        ),
        (
            r(r#"{"kind":"tags","match":"any_of","tag_ids":"abc"}"#),
            "'tag_ids' must be an array of UUID strings, found string",
        ),
        (
            r(r#"{"kind":"tags","match":"any_of","tag_ids":["not-a-uuid"]}"#),
            "$.rule.tag_ids[0]: invalid UUID 'not-a-uuid'",
        ),
        (
            r(r#"{"kind":"tags","match":"all_of","tag_ids":[42]}"#),
            "$.rule.tag_ids[0]: expected a UUID string, found number",
        ),
        (
            r(r#"{"kind":"tags","match":"untagged","tag_ids":[]}"#),
            "unknown field 'tag_ids' in tags condition",
        ),
        (
            r(r#"{"kind":"project","match":"any_of"}"#),
            "missing required field 'project_ids'",
        ),
        (
            r(r#"{"kind":"project","match":"folder"}"#),
            "unknown project condition match 'folder'",
        ),
        (
            r(r#"{"kind":"estimate","match":"at_most","minutes":-5}"#),
            "$.rule.minutes: 'minutes' must be a non-negative integer, found number",
        ),
        (
            r(r#"{"kind":"estimate","match":"at_most","minutes":1.5}"#),
            "must be a non-negative integer",
        ),
        (
            r(r#"{"kind":"estimate","match":"at_least","minutes":"30"}"#),
            "must be a non-negative integer, found string",
        ),
        (
            r(r#"{"kind":"estimate","match":"at_most","minutes":4294967296}"#),
            "value 4294967296 is out of range",
        ),
        (
            r(r#"{"kind":"estimate","match":"between","min":60,"max":30}"#),
            "estimate min 60 is greater than max 30",
        ),
        (
            r(r#"{"kind":"estimate","match":"between","min":5}"#),
            "missing required field 'max'",
        ),
        (
            r(r#"{"kind":"estimate","match":"missing","minutes":5}"#),
            "unknown field 'minutes' in estimate condition",
        ),
        (
            r(r#"{"kind":"estimate","match":"about","minutes":5}"#),
            "unknown estimate condition match 'about'",
        ),
        (
            r(r#"{"kind":"date","match":"today"}"#),
            "missing required field 'field'",
        ),
        (
            r(r#"{"kind":"date","field":"deadline","match":"today"}"#),
            "$.rule.field: invalid perspective date field 'deadline'",
        ),
        (
            r(r#"{"kind":"date","field":"due"}"#),
            "missing required field 'match'",
        ),
        (
            r(r#"{"kind":"date","field":"due","match":"someday"}"#),
            "unknown date condition match 'someday'",
        ),
        (
            r(r#"{"kind":"date","field":"due","match":"on","date":"2026-02-30"}"#),
            "$.rule.date: '2026-02-30' is not a valid calendar date in YYYY-MM-DD format",
        ),
        (
            r(r#"{"kind":"date","field":"due","match":"on","date":"2026-2-3"}"#),
            "not a valid calendar date in YYYY-MM-DD format",
        ),
        (
            r(r#"{"kind":"date","field":"due","match":"after","date":"2026-12-04T10:00"}"#),
            "not a valid calendar date",
        ),
        (
            r(r#"{"kind":"date","field":"due","match":"before","date":20261204}"#),
            "'date' must be a string, found number",
        ),
        (
            r(r#"{"kind":"date","field":"due","match":"on"}"#),
            "missing required field 'date'",
        ),
        (
            r(
                r#"{"kind":"date","field":"due","match":"between","start":"2026-12-10","end":"2026-12-01"}"#,
            ),
            "start 2026-12-10 is after end 2026-12-01",
        ),
        (
            r(r#"{"kind":"date","field":"defer","match":"overdue"}"#),
            "'overdue' only applies to the due date, not 'defer'",
        ),
        (
            r(r#"{"kind":"date","field":"completed","match":"due_soon"}"#),
            "'due_soon' only applies to the due date",
        ),
        (
            r(r#"{"kind":"date","field":"due","match":"next_days"}"#),
            "missing required field 'days'",
        ),
        (
            r(r#"{"kind":"date","field":"due","match":"last_days","days":36501}"#),
            "relative day count 36501 must be at most 36500",
        ),
        (
            r(r#"{"kind":"date","field":"due","match":"today","days":3}"#),
            "unknown field 'days' in date condition",
        ),
    ];

    for (raw, expected) in cases {
        let message = parse_error(&raw);
        assert!(
            message.contains(expected),
            "input {raw:?}\n  expected message containing {expected:?}\n  got {message:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// 8. Column encodings
// ---------------------------------------------------------------------------

#[test]
fn group_and_sort_names_round_trip_through_strings_columns_and_serde() {
    assert_eq!(
        PerspectiveGroupBy::ALL
            .iter()
            .map(|g| g.as_str())
            .collect::<Vec<_>>(),
        [
            "none", "project", "tag", "due", "planned", "defer", "flagged", "status"
        ]
    );
    assert_eq!(
        PerspectiveSortBy::ALL
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>(),
        [
            "manual",
            "due",
            "planned",
            "defer",
            "title",
            "created",
            "modified",
            "completed",
            "estimate",
            "flagged"
        ]
    );

    for &group in PerspectiveGroupBy::ALL {
        assert_eq!(group.as_str().parse::<PerspectiveGroupBy>().unwrap(), group);
        assert_eq!(group.to_string(), group.as_str());
        assert_eq!(
            PerspectiveGroupBy::from_column(group.to_column()).unwrap(),
            group
        );
        assert_eq!(
            serde_json::to_string(&group).unwrap(),
            format!("\"{}\"", group.as_str())
        );
        assert!(!group.label_zh().is_empty());
    }
    for &sort in PerspectiveSortBy::ALL {
        assert_eq!(sort.as_str().parse::<PerspectiveSortBy>().unwrap(), sort);
        assert_eq!(
            PerspectiveSortBy::from_column(sort.to_column()).unwrap(),
            sort
        );
        assert_eq!(
            serde_json::from_str::<PerspectiveSortBy>(&format!("\"{}\"", sort.as_str())).unwrap(),
            sort
        );
        assert!(!sort.label_zh().is_empty());
    }
    for &status in StatusCondition::ALL {
        assert_eq!(status.as_str().parse::<StatusCondition>().unwrap(), status);
    }
    for &date_field in TaskDateField::ALL {
        assert_eq!(
            date_field.as_str().parse::<TaskDateField>().unwrap(),
            date_field
        );
    }

    // NULL <-> default variant, while the explicit names are still accepted.
    assert_eq!(PerspectiveGroupBy::None.to_column(), None);
    assert_eq!(PerspectiveGroupBy::Tag.to_column(), Some("tag"));
    assert_eq!(
        PerspectiveGroupBy::from_column(None).unwrap(),
        PerspectiveGroupBy::None
    );
    assert_eq!(
        PerspectiveGroupBy::from_column(Some("none")).unwrap(),
        PerspectiveGroupBy::None
    );
    assert_eq!(PerspectiveSortBy::Manual.to_column(), None);
    assert_eq!(PerspectiveSortBy::Due.to_column(), Some("due"));
    assert_eq!(
        PerspectiveSortBy::from_column(Some("manual")).unwrap(),
        PerspectiveSortBy::Manual
    );

    for bad in ["", "Project", "colour", " tag"] {
        let message = validation_message(PerspectiveGroupBy::from_column(Some(bad)).unwrap_err());
        assert!(
            message.contains("invalid perspective group_by"),
            "{message}"
        );
    }
    let message = validation_message(PerspectiveSortBy::from_column(Some("priority")).unwrap_err());
    assert!(
        message.contains("invalid perspective sort_by 'priority'"),
        "{message}"
    );
}

#[test]
fn spec_round_trips_through_perspective_columns() {
    let spec = PerspectiveSpec {
        rule: every_variant_rule(),
        group_by: PerspectiveGroupBy::Tag,
        sort_by: PerspectiveSortBy::Estimate,
        sort_order: SortOrder::Desc,
    };
    let stamp = utc("2026-12-04T00:00:00.000Z");
    let stored = Perspective {
        id: Uuid::from_u128(7),
        title: "测试透视".to_string(),
        icon: None,
        sort_key: "a0".to_string(),
        filter_rules_json: spec.filter_rules_json().unwrap(),
        group_by: spec.group_by.to_column().map(str::to_string),
        sort_by: spec.sort_by.to_column().map(str::to_string),
        sort_order: spec.sort_order,
        created_at: stamp.clone(),
        modified_at: stamp,
        deleted_at: None,
    };
    assert_eq!(PerspectiveSpec::from_perspective(&stored).unwrap(), spec);

    let match_all = PerspectiveRule::match_all().to_json_string().unwrap();
    assert_eq!(
        match_all,
        r#"{"version":1,"rule":{"kind":"all","rules":[]}}"#
    );
    assert_eq!(
        PerspectiveSpec::from_columns(&match_all, None, None, SortOrder::Asc).unwrap(),
        PerspectiveSpec::default()
    );

    for (rules, group_by, sort_by) in [
        (match_all.as_str(), Some("weekday"), None),
        (match_all.as_str(), None, Some("priority")),
        ("{}", None, None),
    ] {
        assert!(matches!(
            PerspectiveSpec::from_columns(rules, group_by, sort_by, SortOrder::Asc),
            Err(CoreError::Validation(_))
        ));
    }
}

#[test]
fn context_helpers_derive_local_now_and_today() {
    let now_utc = Utc.with_ymd_and_hms(2026, 12, 4, 7, 30, 0).unwrap();
    let context = PerspectiveContext::from_utc(now_utc, plus8());
    assert_eq!(context.now_local, local(2026, 12, 4, 15, 30));
    assert_eq!(context.today(), date(2026, 12, 4));
    assert_eq!(
        context.due_soon_days,
        crate::domain::state::DEFAULT_DUE_SOON_DAYS
    );
    assert_eq!(context.with_due_soon_days(5).due_soon_days, 5);
}

#[test]
fn display_labels_are_simplified_chinese() {
    assert_eq!(StatusCondition::NextAction.label_zh(), "下一步");
    assert_eq!(StatusCondition::Blocked.label_zh(), "被阻塞");
    assert_eq!(TaskDateField::Due.label_zh(), "截止日期");
    assert_eq!(DateCondition::NextDays(3).describe_zh(), "未来 3 天内");
    assert_eq!(DateCondition::LastDays(7).describe_zh(), "过去 7 天内");
    assert_eq!(
        DateCondition::Between {
            start: date(2026, 12, 1),
            end: date(2026, 12, 31)
        }
        .describe_zh(),
        "2026-12-01 至 2026-12-31"
    );
    assert_eq!(
        EstimateCondition::AtMost(30).describe_zh(),
        "预计时长不超过 30 分钟"
    );
    assert_eq!(TagCondition::Untagged.label_zh(), "无标签");
    assert_eq!(ProjectCondition::Inbox.label_zh(), "在收件箱");
    assert_eq!(PerspectiveGroupBy::Due.label_zh(), "按截止日期");
    assert_eq!(PerspectiveSortBy::Manual.label_zh(), "手动顺序");
    assert_eq!(DateBucket::Past.label_zh(), "过去");
    assert!(DateCondition::Today.is_relative());
    assert!(DateCondition::Overdue.is_relative());
    assert!(!DateCondition::On(date(2026, 12, 4)).is_relative());
    assert!(!DateCondition::Exists.is_relative());
}

// ---------------------------------------------------------------------------
// 9. Sorting
// ---------------------------------------------------------------------------

fn sorted(tasks: &[TaskItemView], sort_by: PerspectiveSortBy, order: SortOrder) -> Vec<&str> {
    let result = run(
        &PerspectiveSpec {
            sort_by,
            sort_order: order,
            ..PerspectiveSpec::default()
        },
        tasks,
    );
    assert_eq!(result.groups.len(), 1);
    assert_eq!(result.groups[0].task_indices, result.matches);
    titles(&result.matches, tasks)
}

fn sorting_fixture() -> Vec<TaskItemView> {
    vec![
        task("charlie").due("2026-12-06T09:00").est(30).flag(),
        task("Bravo"),
        task("alpha")
            .due("2026-12-05T18:00")
            .est(15)
            .inherited_flag(),
        task("delta").due("2026-12-06T09:00").est(30),
        task("echo"),
    ]
}

#[test]
fn sorting_puts_missing_values_last_and_breaks_ties_by_input_order() {
    use PerspectiveSortBy as S;
    use SortOrder::{Asc, Desc};
    let tasks = sorting_fixture();

    assert_eq!(
        sorted(&tasks, S::Due, Asc),
        ["alpha", "charlie", "delta", "Bravo", "echo"]
    );
    assert_eq!(
        sorted(&tasks, S::Due, Desc),
        ["charlie", "delta", "alpha", "Bravo", "echo"]
    );
    assert_eq!(
        sorted(&tasks, S::Estimate, Asc),
        ["alpha", "charlie", "delta", "Bravo", "echo"]
    );
    assert_eq!(
        sorted(&tasks, S::Estimate, Desc),
        ["charlie", "delta", "alpha", "Bravo", "echo"]
    );
    assert_eq!(
        sorted(&tasks, S::Title, Asc),
        ["alpha", "Bravo", "charlie", "delta", "echo"]
    );
    assert_eq!(
        sorted(&tasks, S::Title, Desc),
        ["echo", "delta", "charlie", "Bravo", "alpha"]
    );
    assert_eq!(
        sorted(&tasks, S::Flagged, Asc),
        ["charlie", "alpha", "Bravo", "delta", "echo"]
    );
    assert_eq!(
        sorted(&tasks, S::Flagged, Desc),
        ["Bravo", "delta", "echo", "charlie", "alpha"]
    );
    let input = ["charlie", "Bravo", "alpha", "delta", "echo"];
    assert_eq!(sorted(&tasks, S::Manual, Asc), input);
    assert_eq!(sorted(&tasks, S::Manual, Desc), input);
}

#[test]
fn sorting_by_defer_and_timestamps() {
    use PerspectiveSortBy as S;
    use SortOrder::{Asc, Desc};
    let tasks = [
        task("late")
            .defer("2026-12-10T08:00")
            .created("2026-11-03T00:00:00.000Z")
            .modified("2026-11-10T00:00:00.000Z")
            .completed_at("2026-12-02T10:00:00.000Z"),
        task("none")
            .created("2026-11-01T00:00:00.000Z")
            .modified("2026-11-20T00:00:00.000Z"),
        task("early")
            .defer("2026-12-01T00:00")
            .created("2026-11-02T00:00:00.000Z")
            .modified("2026-11-10T00:00:00.000Z")
            .completed_at("2026-12-01T10:00:00.000Z"),
    ];

    assert_eq!(sorted(&tasks, S::Defer, Asc), ["early", "late", "none"]);
    assert_eq!(sorted(&tasks, S::Defer, Desc), ["late", "early", "none"]);
    assert_eq!(sorted(&tasks, S::Created, Asc), ["none", "early", "late"]);
    assert_eq!(sorted(&tasks, S::Created, Desc), ["late", "early", "none"]);
    assert_eq!(sorted(&tasks, S::Modified, Asc), ["late", "early", "none"]);
    assert_eq!(sorted(&tasks, S::Modified, Desc), ["none", "late", "early"]);
    assert_eq!(sorted(&tasks, S::Completed, Asc), ["early", "late", "none"]);
    assert_eq!(
        sorted(&tasks, S::Completed, Desc),
        ["late", "early", "none"]
    );
}

#[test]
fn title_sort_is_case_insensitive_with_stable_ties_and_minute_precision_dates() {
    use PerspectiveSortBy as S;
    use SortOrder::{Asc, Desc};
    let tasks = [task("Alpha"), task("alpha"), task("ALPHA")];
    assert_eq!(sorted(&tasks, S::Title, Asc), ["Alpha", "alpha", "ALPHA"]);
    assert_eq!(sorted(&tasks, S::Title, Desc), ["Alpha", "alpha", "ALPHA"]);

    let timed = [
        task("09:00").due("2026-12-06T09:00"),
        task("08:59").due("2026-12-06T08:59"),
    ];
    assert_eq!(sorted(&timed, S::Due, Asc), ["08:59", "09:00"]);
}

// ---------------------------------------------------------------------------
// 10. Grouping
// ---------------------------------------------------------------------------

fn grouped(
    tasks: &[TaskItemView],
    rule: PerspectiveRule,
    group_by: PerspectiveGroupBy,
    sort_by: PerspectiveSortBy,
    sort_order: SortOrder,
) -> Vec<(PerspectiveGroupKey, String, Vec<String>)> {
    let result = run(
        &PerspectiveSpec {
            rule,
            group_by,
            sort_by,
            sort_order,
        },
        tasks,
    );
    result
        .groups
        .into_iter()
        .map(|group| {
            let members = titles(&group.task_indices, tasks)
                .into_iter()
                .map(str::to_string)
                .collect();
            (group.key, group.title, members)
        })
        .collect()
}

fn group(
    key: PerspectiveGroupKey,
    title: &str,
    members: &[&str],
) -> (PerspectiveGroupKey, String, Vec<String>) {
    (
        key,
        title.to_string(),
        members.iter().map(|m| m.to_string()).collect(),
    )
}

#[test]
fn no_grouping_yields_one_group_or_none_at_all() {
    let tasks = [task("b"), task("a")];
    assert_eq!(
        grouped(
            &tasks,
            PerspectiveRule::match_all(),
            PerspectiveGroupBy::None,
            PerspectiveSortBy::Title,
            SortOrder::Asc
        ),
        [group(PerspectiveGroupKey::All, "全部", &["a", "b"])]
    );

    let empty = run(
        &PerspectiveSpec::new(PerspectiveRule::Any(Vec::new())),
        &tasks,
    );
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert!(empty.groups.is_empty());
}

#[test]
fn project_groups_put_inbox_first_then_follow_input_outline_order() {
    let zeta = Uuid::from_u128(0x2);
    let alpha = Uuid::from_u128(0x1);
    let tasks = [
        task("z1").in_project(zeta, "Zeta").flag(),
        task("inbox b"),
        task("a1").in_project(alpha, "Alpha"),
        task("z2").in_project(zeta, "Zeta"),
        task("inbox a"),
    ];
    let by_project = |rule, order| {
        grouped(
            &tasks,
            rule,
            PerspectiveGroupBy::Project,
            PerspectiveSortBy::Title,
            order,
        )
    };

    assert_eq!(
        by_project(PerspectiveRule::match_all(), SortOrder::Asc),
        [
            group(
                PerspectiveGroupKey::Inbox,
                "收件箱",
                &["inbox a", "inbox b"]
            ),
            group(PerspectiveGroupKey::Project(zeta), "Zeta", &["z1", "z2"]),
            group(PerspectiveGroupKey::Project(alpha), "Alpha", &["a1"]),
        ]
    );
    // Group order ignores the sort direction; only members are reversed.
    assert_eq!(
        by_project(PerspectiveRule::match_all(), SortOrder::Desc),
        [
            group(
                PerspectiveGroupKey::Inbox,
                "收件箱",
                &["inbox b", "inbox a"]
            ),
            group(PerspectiveGroupKey::Project(zeta), "Zeta", &["z2", "z1"]),
            group(PerspectiveGroupKey::Project(alpha), "Alpha", &["a1"]),
        ]
    );
    // Only matching tasks decide the project order: without z1, Alpha's a1 comes first.
    assert_eq!(
        by_project(PerspectiveRule::Flagged(false), SortOrder::Asc),
        [
            group(
                PerspectiveGroupKey::Inbox,
                "收件箱",
                &["inbox a", "inbox b"]
            ),
            group(PerspectiveGroupKey::Project(alpha), "Alpha", &["a1"]),
            group(PerspectiveGroupKey::Project(zeta), "Zeta", &["z2"]),
        ]
    );

    let mut orphan = task("orphan").in_project(Uuid::from_u128(0x3), "ignored");
    orphan.project_title = None;
    assert_eq!(
        grouped(
            &[orphan],
            PerspectiveRule::match_all(),
            PerspectiveGroupBy::Project,
            PerspectiveSortBy::Manual,
            SortOrder::Asc
        )[0]
        .1,
        "未命名项目"
    );
}

#[test]
fn tag_groups_list_multi_tag_tasks_under_every_tag() {
    let home = tag(2, "Home", "a0");
    let work = tag(1, "Work", "a1");
    let errands = tag(3, "Errands", "a1");
    let tasks = [
        task("both").tagged(&[&work, &home]),
        task("work only").tagged(&[&work]),
        task("untagged"),
        task("errand").tagged(&[&errands]),
        task("duplicate tag").tagged(&[&home, &home]),
    ];
    let result = run(
        &PerspectiveSpec {
            group_by: PerspectiveGroupBy::Tag,
            ..PerspectiveSpec::default()
        },
        &tasks,
    );
    assert_eq!(result.len(), 5, "each task is matched once");
    assert_eq!(
        result
            .groups
            .iter()
            .map(|g| g.task_indices.len())
            .sum::<usize>(),
        6,
        "`both` is listed under two tags"
    );
    assert_eq!(
        grouped(
            &tasks,
            PerspectiveRule::match_all(),
            PerspectiveGroupBy::Tag,
            PerspectiveSortBy::Manual,
            SortOrder::Asc
        ),
        [
            group(
                PerspectiveGroupKey::Tag(home.id),
                "Home",
                &["both", "duplicate tag"]
            ),
            // Same sort_key as Work: ordered by title.
            group(PerspectiveGroupKey::Tag(errands.id), "Errands", &["errand"]),
            group(
                PerspectiveGroupKey::Tag(work.id),
                "Work",
                &["both", "work only"]
            ),
            group(PerspectiveGroupKey::Untagged, "无标签", &["untagged"]),
        ]
    );
}

#[test]
fn date_buckets_classify_relative_to_today() {
    let today = date(2026, 12, 4);
    let expected = [
        (-1, DateBucket::Past),
        (0, DateBucket::Today),
        (1, DateBucket::Tomorrow),
        (2, DateBucket::NextSevenDays),
        (7, DateBucket::NextSevenDays),
        (8, DateBucket::Later),
        (400, DateBucket::Later),
        (-400, DateBucket::Past),
    ];
    for (offset, bucket) in expected {
        let day = today + TimeDelta::days(offset);
        assert_eq!(
            DateBucket::classify(Some(day), today),
            bucket,
            "offset {offset}"
        );
    }
    assert_eq!(DateBucket::classify(None, today), DateBucket::NoDate);
    assert_eq!(
        DateBucket::ALL
            .iter()
            .map(|b| b.as_str())
            .collect::<Vec<_>>(),
        [
            "past",
            "today",
            "tomorrow",
            "next_seven_days",
            "later",
            "no_date"
        ]
    );
}

#[test]
fn due_groups_follow_bucket_order_with_sorted_members() {
    let tasks = [
        task("later").due("2026-12-12T09:00"),
        task("no due"),
        task("tomorrow").due("2026-12-05T23:59"),
        task("past").due("2026-12-01T23:59"),
        task("today late").due("2026-12-04T23:59"),
        task("week edge").due("2026-12-11T23:59"),
        task("today early (passed)").due("2026-12-04T09:00"),
        task("day after").due("2026-12-06T00:00"),
    ];
    let by_due = |order| {
        grouped(
            &tasks,
            PerspectiveRule::match_all(),
            PerspectiveGroupBy::Due,
            PerspectiveSortBy::Due,
            order,
        )
    };
    use DateBucket as B;
    use PerspectiveGroupKey::Due;

    assert_eq!(
        by_due(SortOrder::Asc),
        [
            group(Due(B::Past), "过去", &["past"]),
            group(
                Due(B::Today),
                "今天",
                &["today early (passed)", "today late"]
            ),
            group(Due(B::Tomorrow), "明天", &["tomorrow"]),
            group(
                Due(B::NextSevenDays),
                "未来 7 天",
                &["day after", "week edge"]
            ),
            group(Due(B::Later), "更晚", &["later"]),
            group(Due(B::NoDate), "无截止日期", &["no due"]),
        ]
    );
    assert_eq!(
        by_due(SortOrder::Desc),
        [
            group(Due(B::Past), "过去", &["past"]),
            group(
                Due(B::Today),
                "今天",
                &["today late", "today early (passed)"]
            ),
            group(Due(B::Tomorrow), "明天", &["tomorrow"]),
            group(
                Due(B::NextSevenDays),
                "未来 7 天",
                &["week edge", "day after"]
            ),
            group(Due(B::Later), "更晚", &["later"]),
            group(Due(B::NoDate), "无截止日期", &["no due"]),
        ]
    );
}

#[test]
fn defer_flag_and_status_groups_use_fixed_orders() {
    let tasks = [
        task("dropped").dropped_at("2026-12-01T00:00:00.000Z"),
        task("plain blocked")
            .blocked(BlockReason::SequentialOrder)
            .defer("2026-12-04T08:00"),
        task("flagged done")
            .flag()
            .completed_at("2026-12-01T00:00:00.000Z")
            .defer("2026-12-01T00:00"),
        task("inherited flag available").inherited_flag(),
    ];
    let by = |group_by| {
        grouped(
            &tasks,
            PerspectiveRule::match_all(),
            group_by,
            PerspectiveSortBy::Manual,
            SortOrder::Asc,
        )
    };

    assert_eq!(
        by(PerspectiveGroupBy::Defer),
        [
            group(
                PerspectiveGroupKey::Defer(DateBucket::Past),
                "过去",
                &["flagged done"]
            ),
            group(
                PerspectiveGroupKey::Defer(DateBucket::Today),
                "今天",
                &["plain blocked"]
            ),
            group(
                PerspectiveGroupKey::Defer(DateBucket::NoDate),
                "无推迟日期",
                &["dropped", "inherited flag available"]
            ),
        ]
    );
    assert_eq!(
        by(PerspectiveGroupBy::Flagged),
        [
            group(
                PerspectiveGroupKey::Flagged(true),
                "已标注",
                &["flagged done", "inherited flag available"]
            ),
            group(
                PerspectiveGroupKey::Flagged(false),
                "未标注",
                &["dropped", "plain blocked"]
            ),
        ]
    );
    assert_eq!(
        by(PerspectiveGroupBy::Status),
        [
            group(
                PerspectiveGroupKey::Status(TaskAvailability::Available),
                "可执行",
                &["inherited flag available"]
            ),
            group(
                PerspectiveGroupKey::Status(TaskAvailability::Blocked),
                "被阻塞",
                &["plain blocked"]
            ),
            group(
                PerspectiveGroupKey::Status(TaskAvailability::Completed),
                "已完成",
                &["flagged done"]
            ),
            group(
                PerspectiveGroupKey::Status(TaskAvailability::Dropped),
                "已放弃",
                &["dropped"]
            ),
        ]
    );
}

// ---------------------------------------------------------------------------
// 11. 今天可做
// ---------------------------------------------------------------------------

fn doable_today_fixture() -> Vec<TaskItemView> {
    let chores = Uuid::from_u128(0xC0);
    vec![
        task("逾期的报销").due("2026-12-03T23:59").est(45),
        task("今天交周报").due("2026-12-04T18:00").est(30),
        task("给妈妈打电话").flag(),
        task("今天开始整理照片").defer("2026-12-04T08:00").est(10),
        task("明天的会").due("2026-12-05T10:00").est(15),
        task("被挡住的今日任务")
            .due("2026-12-04T18:00")
            .est(5)
            .blocked(BlockReason::SequentialOrder),
        task("已完成的旗标任务")
            .flag()
            .completed_at("2026-12-04T01:00:00.000Z"),
        task("今晚才开始")
            .defer("2026-12-04T20:00")
            .due("2026-12-04T23:59")
            .blocked(BlockReason::Deferred),
        task("继承旗标的长任务")
            .in_project(chores, "家务")
            .inherited_flag()
            .est(120),
    ]
}

#[test]
fn doable_today_selects_available_tasks_that_are_due_deferred_until_or_flagged_today() {
    let tasks = doable_today_fixture();
    let spec = PerspectiveSpec::doable_today();
    assert_eq!(spec.group_by, PerspectiveGroupBy::Due);
    assert_eq!(spec.sort_by, PerspectiveSortBy::Due);
    assert_eq!(spec.sort_order, SortOrder::Asc);

    let result = run(&spec, &tasks);
    assert_eq!(
        titles(&result.matches, &tasks),
        [
            "逾期的报销",
            "今天交周报",
            "给妈妈打电话",
            "今天开始整理照片",
            "继承旗标的长任务"
        ]
    );
    let groups: Vec<(&str, Vec<&str>)> = result
        .groups
        .iter()
        .map(|g| (g.title.as_str(), titles(&g.task_indices, &tasks)))
        .collect();
    assert_eq!(
        groups,
        [
            ("过去", vec!["逾期的报销"]),
            ("今天", vec!["今天交周报"]),
            (
                "无截止日期",
                vec!["给妈妈打电话", "今天开始整理照片", "继承旗标的长任务"]
            ),
        ]
    );
}

#[test]
fn doable_today_within_a_time_budget_adds_an_estimate_cap() {
    let tasks = doable_today_fixture();
    let result = run(&PerspectiveSpec::doable_today_within(30), &tasks);
    assert_eq!(
        titles(&result.matches, &tasks),
        ["今天交周报", "今天开始整理照片"]
    );
}

#[test]
fn acceptance_stored_doable_today_perspective_with_relative_date_and_estimate_conditions() {
    // v0.3 acceptance: a custom perspective containing relative-date and estimated-duration
    // conditions builds a "今天可做" view, end to end through the stored column format.
    let spec = PerspectiveSpec::doable_today_within(30);
    let json = spec.filter_rules_json().unwrap();
    assert!(json.contains(r#"{"kind":"date","field":"due","match":"today"}"#));
    assert!(json.contains(r#"{"kind":"date","field":"due","match":"overdue"}"#));
    assert!(json.contains(r#"{"kind":"estimate","match":"at_most","minutes":30}"#));

    let stamp = utc("2026-12-04T00:00:00.000Z");
    let stored = Perspective {
        id: Uuid::from_u128(0x70DA7),
        title: DOABLE_TODAY_TITLE.to_string(),
        icon: None,
        sort_key: "a0".to_string(),
        filter_rules_json: json,
        group_by: spec.group_by.to_column().map(str::to_string),
        sort_by: spec.sort_by.to_column().map(str::to_string),
        sort_order: spec.sort_order,
        created_at: stamp.clone(),
        modified_at: stamp,
        deleted_at: None,
    };
    assert_eq!(stored.group_by.as_deref(), Some("due"));
    assert_eq!(stored.sort_by.as_deref(), Some("due"));

    let loaded = PerspectiveSpec::from_perspective(&stored).unwrap();
    assert_eq!(loaded, spec);
    let tasks = doable_today_fixture();
    let result = loaded.evaluate(&tasks, &ctx()).unwrap();
    assert_eq!(
        titles(&result.matches, &tasks),
        ["今天交周报", "今天开始整理照片"]
    );

    // Relative conditions roll with the clock: the next morning, tomorrow's meeting is due
    // "today", yesterday's report is overdue, and the photo task's defer day has passed.
    let next_morning = PerspectiveContext::new(local(2026, 12, 5, 9, 0), plus8());
    let uncapped = PerspectiveSpec::doable_today()
        .evaluate(&tasks, &next_morning)
        .unwrap();
    assert_eq!(
        titles(&uncapped.matches, &tasks),
        [
            "逾期的报销",
            "今天交周报",
            "明天的会",
            "给妈妈打电话",
            "继承旗标的长任务"
        ]
    );
}

// ---------------------------------------------------------------------------
// 12. Scale
// ---------------------------------------------------------------------------

struct Lcg(u64);

impl Lcg {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % bound
    }
}

#[test]
fn five_thousand_generated_tasks_match_an_independent_oracle() {
    const N: usize = 5_000;
    let today = date(2026, 12, 4);
    let context = ctx();
    let tags: Vec<Tag> = (0..6u128)
        .map(|i| tag(100 + i, &format!("标签{i}"), &format!("a{i}")))
        .collect();
    let projects: Vec<Uuid> = (0..5u128).map(|i| Uuid::from_u128(500 + i)).collect();
    let mut rng = Lcg(0x5EED);
    let stamp = |rng: &mut Lcg| {
        let day = today + TimeDelta::days(rng.below(41) as i64 - 20);
        format!(
            "{}T{:02}:{:02}",
            day.format("%Y-%m-%d"),
            rng.below(24),
            rng.below(60)
        )
    };

    let tasks: Vec<TaskItemView> = (0..N)
        .map(|i| {
            let mut v = task(&format!("任务{i:04}"));
            v = match rng.below(10) {
                0 => v.completed_at("2026-12-01T00:00:00.000Z"),
                1 => v.dropped_at("2026-12-01T00:00:00.000Z"),
                2 | 3 => v.blocked(BlockReason::Deferred),
                4 => v.closed_ancestor(),
                _ if rng.below(2) == 0 => v.next(),
                _ => v,
            };
            if rng.below(3) == 0 {
                v = v.due(&stamp(&mut rng));
            }
            if rng.below(4) == 0 {
                v = v.defer(&stamp(&mut rng));
            }
            v = match rng.below(5) {
                0 => v.flag(),
                1 => v.inherited_flag(),
                _ => v,
            };
            if rng.below(3) > 0 {
                v = v.est(rng.below(121) as u32);
            }
            let mask = rng.below(64);
            let chosen: Vec<&Tag> = tags
                .iter()
                .enumerate()
                .filter(|(bit, _)| mask & (1 << bit) != 0)
                .map(|(_, t)| t)
                .collect();
            v = v.tagged(&chosen);
            let project = rng.below(6) as usize;
            if project < projects.len() {
                v = v.in_project(projects[project], &format!("项目{project}"));
            }
            if rng.below(50) == 0 {
                v = v.deleted();
            }
            v
        })
        .collect();

    let (t0, t1, t2, t3) = (tags[0].id, tags[1].id, tags[2].id, tags[3].id);
    let excluded_project = projects[4];
    let rule = PerspectiveRule::all([
        PerspectiveRule::Status(StatusCondition::Remaining),
        PerspectiveRule::any([
            PerspectiveRule::all([
                due(DateCondition::NextDays(7)),
                PerspectiveRule::negate(flagged()),
            ]),
            PerspectiveRule::all([
                flagged(),
                PerspectiveRule::Estimate(EstimateCondition::AtMost(30)),
            ]),
            PerspectiveRule::all([
                PerspectiveRule::Tags(TagCondition::AnyOf(vec![t0, t1])),
                PerspectiveRule::negate(PerspectiveRule::Tags(TagCondition::AllOf(vec![t2, t3]))),
            ]),
            due(DateCondition::Overdue),
        ]),
        PerspectiveRule::negate(PerspectiveRule::Project(ProjectCondition::AnyOf(vec![
            excluded_project,
        ]))),
    ]);

    // Oracle written directly against the raw fields, independent of the engine.
    let due_naive = |v: &TaskItemView| v.effective.effective_due_at.as_ref().map(|d| d.to_naive());
    let oracle = |v: &TaskItemView| {
        if v.task.deleted_at.is_some()
            || v.task.completed_at.is_some()
            || v.task.dropped_at.is_some()
            || v.has_closed_ancestor
            || v.project_status.is_some_and(ProjectStatus::is_closed)
        {
            return false;
        }
        let due = due_naive(v);
        let due_within_week =
            due.is_some_and(|d| d.date() >= today && d.date() <= today + TimeDelta::days(7));
        let overdue = due.is_some_and(|d| d < context.now_local);
        let is_flagged = v.effective.effective_flagged;
        let has = |id: Uuid| v.tags.iter().any(|t| t.id == id);
        let short = v.task.estimated_minutes.is_some_and(|m| m <= 30);
        let in_excluded = v.task.project_id == Some(excluded_project);
        ((due_within_week && !is_flagged)
            || (is_flagged && short)
            || ((has(t0) || has(t1)) && !(has(t2) && has(t3)))
            || overdue)
            && !in_excluded
    };
    let mut expected: Vec<usize> = (0..N).filter(|&i| oracle(&tasks[i])).collect();
    expected.sort_by_key(|&i| (due_naive(&tasks[i]).is_none(), due_naive(&tasks[i]), i));
    assert!(
        expected.len() > 500 && expected.len() < N,
        "fixture should be selective but not trivial: {}",
        expected.len()
    );

    let spec = PerspectiveSpec {
        rule,
        group_by: PerspectiveGroupBy::Tag,
        sort_by: PerspectiveSortBy::Due,
        sort_order: SortOrder::Asc,
    };
    let started = Instant::now();
    let result = evaluate_perspective(&spec, &tasks, &context).unwrap();
    let elapsed = started.elapsed();
    eprintln!(
        "evaluated {N} tasks -> {} matches in {elapsed:?}",
        result.len()
    );
    assert_eq!(result.matches, expected);

    // Tag groups: every tag in sort-key order, then untagged, each holding exactly the
    // matching tasks that carry it, in sort order.
    let mut expected_groups: Vec<(PerspectiveGroupKey, Vec<usize>)> = tags
        .iter()
        .map(|t| {
            let members = expected
                .iter()
                .copied()
                .filter(|&i| tasks[i].tags.iter().any(|x| x.id == t.id))
                .collect();
            (PerspectiveGroupKey::Tag(t.id), members)
        })
        .collect();
    expected_groups.push((
        PerspectiveGroupKey::Untagged,
        expected
            .iter()
            .copied()
            .filter(|&i| tasks[i].tags.is_empty())
            .collect(),
    ));
    expected_groups.retain(|(_, members)| !members.is_empty());
    let actual_groups: Vec<(PerspectiveGroupKey, Vec<usize>)> = result
        .groups
        .iter()
        .map(|g| (g.key.clone(), g.task_indices.clone()))
        .collect();
    assert_eq!(actual_groups, expected_groups);

    // Project grouping partitions the same matches.
    let by_project = evaluate_perspective(
        &PerspectiveSpec {
            group_by: PerspectiveGroupBy::Project,
            ..spec.clone()
        },
        &tasks,
        &context,
    )
    .unwrap();
    assert_eq!(by_project.groups[0].key, PerspectiveGroupKey::Inbox);
    let mut partitioned: Vec<usize> = Vec::new();
    for g in &by_project.groups {
        for &i in &g.task_indices {
            let expected_key = match tasks[i].task.project_id {
                Some(id) => PerspectiveGroupKey::Project(id),
                None => PerspectiveGroupKey::Inbox,
            };
            assert_eq!(g.key, expected_key);
            partitioned.push(i);
        }
    }
    partitioned.sort_unstable();
    let mut all_matches = expected.clone();
    all_matches.sort_unstable();
    assert_eq!(partitioned, all_matches);
}

// ---------------------------------------------------------------------------
// OPT-17: TaskDateField::Planned codec, validation & evaluation tests
// ---------------------------------------------------------------------------

#[test]
fn opt17_planned_date_field_label_and_all_listing() {
    assert_eq!(TaskDateField::Planned.as_str(), "planned");
    assert_eq!(TaskDateField::Planned.label_zh(), "计划日期");
    assert_eq!(
        "planned".parse::<TaskDateField>().unwrap(),
        TaskDateField::Planned
    );
    assert!(TaskDateField::ALL.contains(&TaskDateField::Planned));
}

#[test]
fn opt17_planned_date_field_codec_round_trip_and_overdue_rejection() {
    let conditions = [
        DateCondition::Exists,
        DateCondition::Missing,
        DateCondition::Today,
        DateCondition::NextDays(5),
        DateCondition::LastDays(3),
        DateCondition::Before(date(2026, 12, 10)),
        DateCondition::On(date(2026, 12, 4)),
        DateCondition::After(date(2026, 12, 4)),
        DateCondition::Between {
            start: date(2026, 12, 1),
            end: date(2026, 12, 15),
        },
    ];
    for condition in conditions {
        let rule = PerspectiveRule::date(TaskDateField::Planned, condition);
        let encoded = rule.to_json_string().unwrap();
        assert!(encoded.contains(r#""field":"planned""#));
        let decoded = PerspectiveRule::from_json_str(&encoded).unwrap();
        assert_eq!(decoded, rule);
    }

    // Overdue and DueSoon are strictly rejected for Planned.
    for invalid_cond in [DateCondition::Overdue, DateCondition::DueSoon] {
        let bad = PerspectiveRule::date(TaskDateField::Planned, invalid_cond);
        assert!(bad.validate().is_err());
        let raw = format!(
            r#"{{"version":1,"rule":{{"kind":"date","field":"planned","match":"{}"}}}}"#,
            invalid_cond.match_str()
        );
        assert!(PerspectiveRule::from_json_str(&raw).is_err());
    }
}

#[test]
fn opt17_planned_date_rule_evaluates_direct_and_inherited_planned_at() {
    let mut t_none = task("无计划");
    let mut t_past = task("过去计划");
    t_past.task.planned_at = Some(floating("2026-12-02T09:00"));
    t_past.effective.effective_planned_at = Some(floating("2026-12-02T09:00"));

    let mut t_today = task("今日计划");
    t_today.task.planned_at = Some(floating("2026-12-04T09:00"));
    t_today.effective.effective_planned_at = Some(floating("2026-12-04T09:00"));

    let mut t_inherited = task("继承项目计划");
    t_inherited.effective.effective_planned_at = Some(floating("2026-12-07T00:00"));

    let mut t_far = task("远期计划");
    t_far.task.planned_at = Some(floating("2026-12-20T09:00"));
    t_far.effective.effective_planned_at = Some(floating("2026-12-20T09:00"));

    // Keep unused mutable warning clean.
    t_none.task.planned_at = None;
    let tasks = vec![t_none, t_past, t_today, t_inherited, t_far];

    let eval_titles = |cond: DateCondition| -> Vec<String> {
        let spec = PerspectiveSpec {
            rule: PerspectiveRule::date(TaskDateField::Planned, cond),
            group_by: PerspectiveGroupBy::None,
            sort_by: PerspectiveSortBy::Manual,
            sort_order: SortOrder::Asc,
        };
        let res = evaluate_perspective(&spec, &tasks, &ctx()).unwrap();
        res.matches
            .into_iter()
            .map(|idx| tasks[idx].task.title.clone())
            .collect()
    };

    assert_eq!(eval_titles(DateCondition::Missing), vec!["无计划"]);
    assert_eq!(
        eval_titles(DateCondition::Exists),
        vec!["过去计划", "今日计划", "继承项目计划", "远期计划"]
    );
    assert_eq!(eval_titles(DateCondition::Today), vec!["今日计划"]);
    assert_eq!(
        eval_titles(DateCondition::LastDays(3)),
        vec!["过去计划", "今日计划"]
    );
    assert_eq!(
        eval_titles(DateCondition::NextDays(4)),
        vec!["今日计划", "继承项目计划"]
    );
    assert_eq!(
        eval_titles(DateCondition::Before(date(2026, 12, 4))),
        vec!["过去计划"]
    );
    assert_eq!(
        eval_titles(DateCondition::On(date(2026, 12, 7))),
        vec!["继承项目计划"]
    );
    assert_eq!(
        eval_titles(DateCondition::After(date(2026, 12, 7))),
        vec!["远期计划"]
    );
    assert_eq!(
        eval_titles(DateCondition::Between {
            start: date(2026, 12, 4),
            end: date(2026, 12, 7),
        }),
        vec!["今日计划", "继承项目计划"]
    );
}
