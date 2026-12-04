//! End-to-end checks of the custom perspective engine (`F-53`) over task views hydrated by the
//! real storage layer, including the v0.3 "今天可做" acceptance scenario.

use std::collections::BTreeSet;

use chrono::{FixedOffset, NaiveDate, NaiveDateTime};
use fovea_core::{
    CreateProjectInput, CreateTagInput, CreateTaskInput, DOABLE_TODAY_TITLE, DateBucket,
    Perspective, PerspectiveContext, PerspectiveGroupBy, PerspectiveGroupKey, PerspectiveRule,
    PerspectiveSortBy, PerspectiveSpec, ProjectStatus, ProjectType, SortOrder, StatusCondition,
    Storage, TaskAvailability, TaskItemView, TaskLifecycleStatus, TaskViewFilter,
    UpdateProjectInput, UtcTimestamp, evaluate_perspective, normalize_defer_at, normalize_due_at,
};
use uuid::Uuid;

fn now() -> NaiveDateTime {
    NaiveDate::from_ymd_opt(2026, 12, 4)
        .unwrap()
        .and_hms_opt(15, 30, 0)
        .unwrap()
}

fn context() -> PerspectiveContext<FixedOffset> {
    PerspectiveContext::new(now(), FixedOffset::east_opt(8 * 3600).unwrap())
}

/// Every task, hydrated the way a workspace-wide perspective source would provide them:
/// Inbox first, then each project in sidebar order, each container in outline order.
fn all_views(storage: &Storage) -> Vec<TaskItemView> {
    let mut views = storage
        .list_inbox_tasks_filtered(TaskViewFilter::All, now())
        .unwrap();
    for summary in storage.list_projects(true).unwrap() {
        views.extend(
            storage
                .list_project_tasks_filtered(summary.project.id, TaskViewFilter::All, now())
                .unwrap(),
        );
    }
    views
}

fn titles(indices: &[usize], views: &[TaskItemView]) -> Vec<String> {
    indices
        .iter()
        .map(|&i| views[i].task.title.clone())
        .collect()
}

struct Workspace {
    storage: Storage,
    phone_tag: Uuid,
    report_project: Uuid,
}

fn workspace() -> Workspace {
    let mut storage = Storage::open_in_memory().unwrap();
    let phone_tag = storage
        .create_tag(CreateTagInput {
            title: "电话".into(),
            ..Default::default()
        })
        .unwrap()
        .id;

    let add = |storage: &mut Storage, input: CreateTaskInput| storage.create_task(input).unwrap();

    add(
        &mut storage,
        CreateTaskInput {
            title: "回复客户邮件".into(),
            due_at: Some(normalize_due_at("2026-12-04T18:00").unwrap()),
            estimated_minutes: Some(15),
            tag_ids: vec![phone_tag],
            ..Default::default()
        },
    );
    add(
        &mut storage,
        CreateTaskInput {
            title: "买牛奶".into(),
            flagged: true,
            estimated_minutes: Some(10),
            ..Default::default()
        },
    );
    add(
        &mut storage,
        CreateTaskInput {
            title: "明天的面试准备".into(),
            due_at: Some(normalize_due_at("2026-12-05").unwrap()),
            estimated_minutes: Some(60),
            ..Default::default()
        },
    );
    add(
        &mut storage,
        CreateTaskInput {
            title: "推迟到明天的旗标任务".into(),
            defer_at: Some(normalize_defer_at("2026-12-05").unwrap()),
            flagged: true,
            estimated_minutes: Some(5),
            ..Default::default()
        },
    );
    let finished = add(
        &mut storage,
        CreateTaskInput {
            title: "已完成的今日任务".into(),
            due_at: Some(normalize_due_at("2026-12-04").unwrap()),
            estimated_minutes: Some(5),
            ..Default::default()
        },
    );
    storage
        .set_task_status_at(finished.id, TaskLifecycleStatus::Completed, now())
        .unwrap();

    // Sequential project whose date-only due (2026-12-03 23:59) is inherited and overdue.
    let report = storage
        .create_project(CreateProjectInput {
            title: "季度报告".into(),
            project_type: ProjectType::Sequential,
            due_at: Some(normalize_due_at("2026-12-03").unwrap()),
            ..Default::default()
        })
        .unwrap();
    add(
        &mut storage,
        CreateTaskInput {
            title: "收集数据".into(),
            project_id: Some(report.id),
            estimated_minutes: Some(20),
            ..Default::default()
        },
    );
    add(
        &mut storage,
        CreateTaskInput {
            title: "撰写初稿".into(),
            project_id: Some(report.id),
            estimated_minutes: Some(25),
            tag_ids: vec![phone_tag],
            ..Default::default()
        },
    );

    // Flagged project: its flag is inherited by every task.
    let chores = storage
        .create_project(CreateProjectInput {
            title: "家务".into(),
            flagged: true,
            ..Default::default()
        })
        .unwrap();
    add(
        &mut storage,
        CreateTaskInput {
            title: "整理衣柜".into(),
            project_id: Some(chores.id),
            estimated_minutes: Some(90),
            ..Default::default()
        },
    );

    // On-hold project: its flagged task is blocked.
    let paused = storage
        .create_project(CreateProjectInput {
            title: "搁置的装修".into(),
            ..Default::default()
        })
        .unwrap();
    storage
        .update_project(
            paused.id,
            UpdateProjectInput {
                status: Some(ProjectStatus::OnHold),
                ..Default::default()
            },
        )
        .unwrap();
    add(
        &mut storage,
        CreateTaskInput {
            title: "选瓷砖".into(),
            project_id: Some(paused.id),
            flagged: true,
            due_at: Some(normalize_due_at("2026-12-04").unwrap()),
            estimated_minutes: Some(30),
            ..Default::default()
        },
    );

    Workspace {
        storage,
        phone_tag,
        report_project: report.id,
    }
}

#[test]
fn hydrated_fixture_has_the_expected_orthogonal_states() {
    let ws = workspace();
    let views = all_views(&ws.storage);
    let state = |title: &str| {
        views
            .iter()
            .find(|v| v.task.title == title)
            .map(|v| v.availability)
            .unwrap()
    };
    assert_eq!(state("收集数据"), TaskAvailability::Available);
    assert_eq!(state("撰写初稿"), TaskAvailability::Blocked);
    assert_eq!(state("推迟到明天的旗标任务"), TaskAvailability::Blocked);
    assert_eq!(state("选瓷砖"), TaskAvailability::Blocked);
    assert_eq!(state("已完成的今日任务"), TaskAvailability::Completed);
    assert_eq!(views.len(), 9);
}

#[test]
fn acceptance_doable_today_view_from_a_stored_perspective() {
    let ws = workspace();
    let views = all_views(&ws.storage);

    // Persist-and-reload through the exact column shapes of the `perspectives` table.
    let spec = PerspectiveSpec::doable_today_within(30);
    let stamp = UtcTimestamp::parse("2026-12-04T00:00:00.000Z").unwrap();
    let stored = Perspective {
        id: Uuid::new_v4(),
        title: DOABLE_TODAY_TITLE.to_string(),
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
    let loaded = PerspectiveSpec::from_perspective(&stored).unwrap();
    assert_eq!(loaded, spec);

    let capped = evaluate_perspective(&loaded, &views, &context()).unwrap();
    assert_eq!(
        titles(&capped.matches, &views),
        ["收集数据", "回复客户邮件", "买牛奶"]
    );
    let groups: Vec<(PerspectiveGroupKey, Vec<String>)> = capped
        .groups
        .iter()
        .map(|g| (g.key.clone(), titles(&g.task_indices, &views)))
        .collect();
    assert_eq!(
        groups,
        [
            (
                PerspectiveGroupKey::Due(DateBucket::Past),
                vec!["收集数据".to_string()]
            ),
            (
                PerspectiveGroupKey::Due(DateBucket::Today),
                vec!["回复客户邮件".to_string()]
            ),
            (
                PerspectiveGroupKey::Due(DateBucket::NoDate),
                vec!["买牛奶".to_string()]
            ),
        ]
    );

    // Without the time budget the long flagged chore shows up too.
    let uncapped = PerspectiveSpec::doable_today()
        .evaluate(&views, &context())
        .unwrap();
    assert_eq!(
        titles(&uncapped.matches, &views),
        ["收集数据", "回复客户邮件", "买牛奶", "整理衣柜"]
    );
}

#[test]
fn perspective_agrees_with_the_built_in_flagged_view() {
    let ws = workspace();
    let views = all_views(&ws.storage);
    let rule = PerspectiveRule::all([
        PerspectiveRule::Status(StatusCondition::Remaining),
        PerspectiveRule::Flagged(true),
    ]);
    let result = evaluate_perspective(&PerspectiveSpec::new(rule), &views, &context()).unwrap();
    let from_perspective: BTreeSet<Uuid> =
        result.matches.iter().map(|&i| views[i].task.id).collect();

    let from_view: BTreeSet<Uuid> = ws
        .storage
        .list_flagged_tasks_filtered(TaskViewFilter::Remaining, now())
        .unwrap()
        .into_iter()
        .map(|v| v.task.id)
        .collect();
    assert_eq!(from_perspective, from_view);
    assert_eq!(from_perspective.len(), 4);
}

#[test]
fn hand_written_json_perspective_groups_tagged_tasks_by_project() {
    let ws = workspace();
    let views = all_views(&ws.storage);
    let json = format!(
        r#"{{"version":1,"rule":{{"kind":"all","rules":[
            {{"kind":"status","is":"remaining"}},
            {{"kind":"tags","match":"any_of","tag_ids":["{}"]}}
        ]}}}}"#,
        ws.phone_tag
    );
    let spec = PerspectiveSpec::from_columns(&json, Some("project"), Some("title"), SortOrder::Asc)
        .unwrap();
    assert_eq!(spec.group_by, PerspectiveGroupBy::Project);
    assert_eq!(spec.sort_by, PerspectiveSortBy::Title);

    let result = spec.evaluate(&views, &context()).unwrap();
    let groups: Vec<(PerspectiveGroupKey, String, Vec<String>)> = result
        .groups
        .iter()
        .map(|g| {
            (
                g.key.clone(),
                g.title.clone(),
                titles(&g.task_indices, &views),
            )
        })
        .collect();
    assert_eq!(
        groups,
        [
            (
                PerspectiveGroupKey::Inbox,
                "收件箱".to_string(),
                vec!["回复客户邮件".to_string()]
            ),
            (
                PerspectiveGroupKey::Project(ws.report_project),
                "季度报告".to_string(),
                vec!["撰写初稿".to_string()]
            ),
        ]
    );
}
