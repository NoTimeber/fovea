use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use chrono::{NaiveDate, NaiveDateTime, TimeDelta};
use fovea_core::{
    BlockReason, CoreError, CreateFolderInput, CreateProjectInput, CreateTagInput, CreateTaskInput,
    DEFAULT_FORECAST_HORIZON_DAYS, DueNotificationKind, ForecastEntryKind, OrderMode,
    ProjectStatus, ProjectType, RepeatAnchor, RepeatRule, RepeatUnit, RepeatWeekday,
    SCHEMA_VERSION, Storage, TagStatus, TaskAvailability, TaskLifecycleStatus, TaskViewFilter,
    UpdateProjectInput, UpdateTagInput, UpdateTaskInput, UtcTimestamp, normalize_defer_at,
    normalize_due_at,
};
use rusqlite::Connection;
use uuid::Uuid;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("fovea-v02-{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).expect("temp dir should be created");
        Self { path }
    }

    fn path(&self) -> &PathBuf {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn dt(y: i32, m: u32, d: u32, h: u32, min: u32) -> NaiveDateTime {
    NaiveDate::from_ymd_opt(y, m, d)
        .unwrap()
        .and_hms_opt(h, min, 0)
        .unwrap()
}

fn date(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

// ===========================================================================
// 1. Schema Migration v1 -> v2
// ===========================================================================

#[test]
fn schema_v1_to_v2_migration_adds_auto_complete_and_backfills_last_reviewed_at() {
    let dir = TempDirGuard::new("migrate-v1-v2");
    let db_path = dir.path().join("legacy_v1.db");
    let created = UtcTimestamp::parse("2026-11-01T08:00:00.000Z").unwrap();
    let proj_id = Uuid::new_v4();

    {
        let conn = Connection::open(&db_path).expect("open raw v1 db");
        conn.execute_batch(include_str!(
            "../src/storage/migrations/0001_initial_schema.sql"
        ))
        .expect("apply v1 schema");
        conn.pragma_update(None, "user_version", 1u32)
            .expect("set user_version=1");
        conn.execute(
            "INSERT INTO projects (
                id, title, sort_key, project_type, status, flagged,
                review_interval_days, last_reviewed_at, created_at, modified_at
             ) VALUES (?1, '旧库项目', 'a0', 'sequential', 'active', 0, 7, NULL, ?2, ?2)",
            (proj_id.to_string(), created.as_str()),
        )
        .expect("insert v1 project");
    }

    let storage = Storage::open(&db_path).expect("upgrade v1 db to v2");
    assert_eq!(storage.schema_version().unwrap(), SCHEMA_VERSION);

    let proj = storage
        .get_project(proj_id)
        .unwrap()
        .expect("legacy project must survive migration");
    assert!(!proj.auto_complete);
    assert_eq!(proj.review_interval_days, Some(7));
    assert_eq!(proj.last_reviewed_at, Some(created));
}

// ===========================================================================
// 2. Orthogonal Task State, Action Groups, Filters & Hierarchy
// ===========================================================================

#[test]
fn sequential_project_blocks_later_siblings_and_unblocks_on_complete_or_drop() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);

    let proj = storage
        .create_project(CreateProjectInput {
            title: "顺序发布流程".into(),
            project_type: ProjectType::Sequential,
            ..Default::default()
        })
        .unwrap();

    let t1 = storage
        .create_task(CreateTaskInput {
            title: "步骤1：冻结代码".into(),
            project_id: Some(proj.id),
            ..Default::default()
        })
        .unwrap();
    let t2 = storage
        .create_task(CreateTaskInput {
            title: "步骤2：运行回归".into(),
            project_id: Some(proj.id),
            ..Default::default()
        })
        .unwrap();
    let t3 = storage
        .create_task(CreateTaskInput {
            title: "步骤3：打标签发布".into(),
            project_id: Some(proj.id),
            ..Default::default()
        })
        .unwrap();

    // Initially only t1 is Available + Next Action; t2 & t3 are Blocked(SequentialOrder).
    let views = storage
        .list_project_tasks_filtered(proj.id, TaskViewFilter::Remaining, now)
        .unwrap();
    assert_eq!(views.len(), 3);
    assert_eq!(views[0].task.id, t1.id);
    assert_eq!(views[0].availability, TaskAvailability::Available);
    assert_eq!(views[0].block_reason, None);
    assert!(views[0].is_next_action);

    assert_eq!(views[1].task.id, t2.id);
    assert_eq!(views[1].availability, TaskAvailability::Blocked);
    assert_eq!(views[1].block_reason, Some(BlockReason::SequentialOrder));
    assert!(!views[1].is_next_action);

    assert_eq!(views[2].task.id, t3.id);
    assert_eq!(views[2].availability, TaskAvailability::Blocked);
    assert_eq!(views[2].block_reason, Some(BlockReason::SequentialOrder));

    // Dropping t1 MUST unblock t2 immediately (dropped siblings never jam sequential projects!).
    storage
        .set_task_status_at(t1.id, TaskLifecycleStatus::Dropped, now)
        .unwrap();
    let avail = storage
        .list_project_tasks_filtered(proj.id, TaskViewFilter::AvailableOnly, now)
        .unwrap();
    assert_eq!(avail.len(), 1);
    assert_eq!(avail[0].task.id, t2.id);
    assert!(avail[0].is_next_action);

    // Completing t2 unblocks t3!
    storage
        .set_task_status_at(t2.id, TaskLifecycleStatus::Completed, now)
        .unwrap();
    let next_only = storage
        .list_project_tasks_filtered(proj.id, TaskViewFilter::NextOnly, now)
        .unwrap();
    assert_eq!(next_only.len(), 1);
    assert_eq!(next_only[0].task.id, t3.id);
    assert!(next_only[0].is_next_action);
}

#[test]
fn parallel_project_exposes_all_available_but_marks_only_first_as_next_action() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);

    let proj = storage
        .create_project(CreateProjectInput {
            title: "并行调研".into(),
            project_type: ProjectType::Parallel,
            ..Default::default()
        })
        .unwrap();

    let t1 = storage
        .create_task(CreateTaskInput {
            title: "延迟任务".into(),
            project_id: Some(proj.id),
            defer_at: Some(normalize_defer_at("2026-12-06").unwrap()),
            ..Default::default()
        })
        .unwrap();
    let t2 = storage
        .create_task(CreateTaskInput {
            title: "并行任务A".into(),
            project_id: Some(proj.id),
            ..Default::default()
        })
        .unwrap();
    let t3 = storage
        .create_task(CreateTaskInput {
            title: "并行任务B".into(),
            project_id: Some(proj.id),
            ..Default::default()
        })
        .unwrap();

    let available = storage
        .list_project_tasks_filtered(proj.id, TaskViewFilter::AvailableOnly, now)
        .unwrap();
    assert_eq!(
        available.iter().map(|v| v.task.id).collect::<Vec<_>>(),
        vec![t2.id, t3.id]
    );
    assert!(available[0].is_next_action);
    assert!(!available[1].is_next_action);

    let next_only = storage
        .list_project_tasks_filtered(proj.id, TaskViewFilter::NextOnly, now)
        .unwrap();
    assert_eq!(
        next_only.iter().map(|v| v.task.id).collect::<Vec<_>>(),
        vec![t2.id]
    );

    // Once t1's defer date arrives, t1 becomes first available (next action).
    let later = dt(2026, 12, 6, 0, 0);
    let next_later = storage
        .list_project_tasks_filtered(proj.id, TaskViewFilter::NextOnly, later)
        .unwrap();
    assert_eq!(
        next_later.iter().map(|v| v.task.id).collect::<Vec<_>>(),
        vec![t1.id]
    );
}

#[test]
fn single_actions_project_marks_all_available_tasks_as_next_actions() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);

    let proj = storage
        .create_project(CreateProjectInput {
            title: "日常杂务".into(),
            project_type: ProjectType::SingleActions,
            ..Default::default()
        })
        .unwrap();

    let t1 = storage
        .create_task(CreateTaskInput {
            title: "交水电费".into(),
            project_id: Some(proj.id),
            ..Default::default()
        })
        .unwrap();
    let t2 = storage
        .create_task(CreateTaskInput {
            title: "取快递".into(),
            project_id: Some(proj.id),
            ..Default::default()
        })
        .unwrap();
    let _t_deferred = storage
        .create_task(CreateTaskInput {
            title: "下周买菜".into(),
            project_id: Some(proj.id),
            defer_at: Some(normalize_defer_at("2026-12-10").unwrap()),
            ..Default::default()
        })
        .unwrap();

    let next_only = storage
        .list_project_tasks_filtered(proj.id, TaskViewFilter::NextOnly, now)
        .unwrap();
    assert_eq!(
        next_only.iter().map(|v| v.task.id).collect::<Vec<_>>(),
        vec![t1.id, t2.id]
    );
    assert!(next_only.iter().all(|v| v.is_next_action));
}

#[test]
fn sequential_action_group_blocks_subtasks_and_propagates_parent_block_to_subtree() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);

    let proj = storage
        .create_project(CreateProjectInput {
            title: "文档编写".into(),
            project_type: ProjectType::Sequential,
            ..Default::default()
        })
        .unwrap();

    let group_a = storage
        .create_task(CreateTaskInput {
            title: "阶段A：大纲".into(),
            project_id: Some(proj.id),
            order_mode: OrderMode::Sequential,
            ..Default::default()
        })
        .unwrap();
    let a1 = storage
        .create_task(CreateTaskInput {
            title: "A1 列出目录".into(),
            parent_task_id: Some(group_a.id),
            ..Default::default()
        })
        .unwrap();
    let a2 = storage
        .create_task(CreateTaskInput {
            title: "A2 评审目录".into(),
            parent_task_id: Some(group_a.id),
            ..Default::default()
        })
        .unwrap();
    let group_b = storage
        .create_task(CreateTaskInput {
            title: "阶段B：正文".into(),
            project_id: Some(proj.id),
            order_mode: OrderMode::Parallel,
            ..Default::default()
        })
        .unwrap();
    let b1 = storage
        .create_task(CreateTaskInput {
            title: "B1 撰写第一章".into(),
            parent_task_id: Some(group_b.id),
            ..Default::default()
        })
        .unwrap();

    let all = storage
        .list_project_tasks_filtered(proj.id, TaskViewFilter::All, now)
        .unwrap();
    // Returned in DFS pre-order with accurate depths!
    assert_eq!(
        all.iter().map(|v| (v.task.id, v.depth)).collect::<Vec<_>>(),
        vec![
            (group_a.id, 0),
            (a1.id, 1),
            (a2.id, 1),
            (group_b.id, 0),
            (b1.id, 1),
        ]
    );

    assert_eq!(all[0].availability, TaskAvailability::Blocked);
    assert_eq!(
        all[0].block_reason,
        Some(BlockReason::HasIncompleteSubtasks)
    );
    assert_eq!(all[0].subtask_count, 2);
    assert_eq!(all[0].completed_subtask_count, 0);

    assert_eq!(all[1].availability, TaskAvailability::Available);
    assert!(all[1].is_next_action);

    assert_eq!(all[2].availability, TaskAvailability::Blocked);
    assert_eq!(all[2].block_reason, Some(BlockReason::SequentialOrder));

    // group_b and its child b1 are BOTH blocked by group_a ahead in the sequential project!
    assert_eq!(all[3].availability, TaskAvailability::Blocked);
    assert_eq!(all[3].block_reason, Some(BlockReason::SequentialOrder));
    assert_eq!(all[4].availability, TaskAvailability::Blocked);
    assert_eq!(all[4].block_reason, Some(BlockReason::SequentialOrder));
}

#[test]
fn action_group_container_restores_available_when_all_subtasks_closed() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);

    let parent = storage
        .create_task(CreateTaskInput {
            title: "准备演示环境".into(),
            ..Default::default()
        })
        .unwrap();
    let c1 = storage
        .create_task(CreateTaskInput {
            title: "安装依赖".into(),
            parent_task_id: Some(parent.id),
            ..Default::default()
        })
        .unwrap();
    let c2 = storage
        .create_task(CreateTaskInput {
            title: "导入样例数据".into(),
            parent_task_id: Some(parent.id),
            ..Default::default()
        })
        .unwrap();

    // While c1 and c2 are open, parent is Blocked(HasIncompleteSubtasks).
    let d0 = storage.get_task_detail_at(parent.id, now).unwrap().unwrap();
    assert_eq!(d0.block_reason, Some(BlockReason::HasIncompleteSubtasks));
    assert_eq!(d0.subtask_count, 2);
    assert_eq!(d0.completed_subtask_count, 0);

    // Complete c1, drop c2 -> zero unfinished subtasks -> parent becomes Available!
    storage
        .set_task_status_at(c1.id, TaskLifecycleStatus::Completed, now)
        .unwrap();
    storage
        .set_task_status_at(c2.id, TaskLifecycleStatus::Dropped, now)
        .unwrap();

    let d1 = storage.get_task_detail_at(parent.id, now).unwrap().unwrap();
    assert_eq!(d1.availability, TaskAvailability::Available);
    assert_eq!(d1.block_reason, None);
    assert!(d1.is_next_action);
    assert_eq!(d1.subtask_count, 2);
    assert_eq!(d1.completed_subtask_count, 1);
}

#[test]
fn defer_date_blocks_until_exact_local_timestamp_and_inherits_from_project_and_parent() {
    let mut storage = Storage::open_in_memory().unwrap();

    let proj = storage
        .create_project(CreateProjectInput {
            title: "下周启动".into(),
            defer_at: Some(normalize_defer_at("2026-12-07T09:00").unwrap()),
            ..Default::default()
        })
        .unwrap();
    let parent = storage
        .create_task(CreateTaskInput {
            title: "父任务".into(),
            project_id: Some(proj.id),
            defer_at: Some(normalize_defer_at("2026-12-08T14:30").unwrap()),
            ..Default::default()
        })
        .unwrap();
    let child = storage
        .create_task(CreateTaskInput {
            title: "子任务".into(),
            parent_task_id: Some(parent.id),
            defer_at: Some(normalize_defer_at("2026-12-05T08:00").unwrap()),
            ..Default::default()
        })
        .unwrap();

    // Effective defer of child is latest = 2026-12-08T14:30 (from parent).
    let before = storage
        .get_task_detail_at(child.id, dt(2026, 12, 8, 14, 29))
        .unwrap()
        .unwrap();
    assert_eq!(before.availability, TaskAvailability::Blocked);
    assert_eq!(before.block_reason, Some(BlockReason::Deferred));

    // At exact 14:30, defer has arrived -> Available!
    let exact = storage
        .get_task_detail_at(child.id, dt(2026, 12, 8, 14, 30))
        .unwrap()
        .unwrap();
    assert_eq!(exact.availability, TaskAvailability::Available);
    assert_eq!(exact.block_reason, None);
}

#[test]
fn on_hold_project_and_on_hold_nested_tags_block_tasks_and_subtasks() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);

    // 1. On-hold project blocks its tasks.
    let hold_proj = storage
        .create_project(CreateProjectInput {
            title: "搁置项目".into(),
            ..Default::default()
        })
        .unwrap();
    storage
        .update_project(
            hold_proj.id,
            UpdateProjectInput {
                status: Some(ProjectStatus::OnHold),
                ..Default::default()
            },
        )
        .unwrap();
    let hold_task = storage
        .create_task(CreateTaskInput {
            title: "搁置项目里的任务".into(),
            project_id: Some(hold_proj.id),
            ..Default::default()
        })
        .unwrap();
    let detail = storage
        .get_task_detail_at(hold_task.id, now)
        .unwrap()
        .unwrap();
    assert_eq!(detail.availability, TaskAvailability::Blocked);
    assert_eq!(detail.block_reason, Some(BlockReason::ProjectOnHold));

    // 2. Nested tag under an OnHold parent tag blocks both the tagged parent task and its subtask!
    let wait_tag = storage
        .create_tag(CreateTagInput {
            title: "等待".into(),
            status: TagStatus::OnHold,
            ..Default::default()
        })
        .unwrap();
    let wait_vendor = storage
        .create_tag(CreateTagInput {
            title: "供应商".into(),
            parent_tag_id: Some(wait_tag.id),
            status: TagStatus::Active,
            ..Default::default()
        })
        .unwrap();

    let tagged_parent = storage
        .create_task(CreateTaskInput {
            title: "等待报价单".into(),
            tag_ids: vec![wait_vendor.id],
            ..Default::default()
        })
        .unwrap();
    let child = storage
        .create_task(CreateTaskInput {
            title: "核对报价明细".into(),
            parent_task_id: Some(tagged_parent.id),
            ..Default::default()
        })
        .unwrap();

    let parent_v = storage
        .get_task_detail_at(tagged_parent.id, now)
        .unwrap()
        .unwrap();
    assert_eq!(parent_v.availability, TaskAvailability::Blocked);
    assert_eq!(parent_v.block_reason, Some(BlockReason::TagOnHold));

    let child_v = storage.get_task_detail_at(child.id, now).unwrap().unwrap();
    assert_eq!(child_v.availability, TaskAvailability::Blocked);
    assert_eq!(child_v.block_reason, Some(BlockReason::TagOnHold));

    // Resuming `wait_tag` unblocks `child` (and leaves `tagged_parent` blocked only by incomplete child).
    storage
        .update_tag(
            wait_tag.id,
            UpdateTagInput {
                status: Some(TagStatus::Active),
                ..Default::default()
            },
        )
        .unwrap();
    let child_after = storage.get_task_detail_at(child.id, now).unwrap().unwrap();
    assert_eq!(child_after.availability, TaskAvailability::Available);
}

#[test]
fn view_filter_four_levels_work_consistently_across_inbox_project_tag_and_flagged() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);

    let tag = storage
        .create_tag(CreateTagInput {
            title: "电脑".into(),
            ..Default::default()
        })
        .unwrap();
    let proj = storage
        .create_project(CreateProjectInput {
            title: "并行开发".into(),
            project_type: ProjectType::Parallel,
            flagged: true,
            ..Default::default()
        })
        .unwrap();

    let t1 = storage
        .create_task(CreateTaskInput {
            title: "第一可执行".into(),
            project_id: Some(proj.id),
            tag_ids: vec![tag.id],
            ..Default::default()
        })
        .unwrap();
    let t2 = storage
        .create_task(CreateTaskInput {
            title: "第二可执行".into(),
            project_id: Some(proj.id),
            tag_ids: vec![tag.id],
            ..Default::default()
        })
        .unwrap();
    let t3 = storage
        .create_task(CreateTaskInput {
            title: "推迟任务".into(),
            project_id: Some(proj.id),
            defer_at: Some(normalize_defer_at("2026-12-10").unwrap()),
            tag_ids: vec![tag.id],
            ..Default::default()
        })
        .unwrap();
    let t4 = storage
        .create_task(CreateTaskInput {
            title: "已完成任务".into(),
            project_id: Some(proj.id),
            tag_ids: vec![tag.id],
            ..Default::default()
        })
        .unwrap();
    storage
        .set_task_status_at(t4.id, TaskLifecycleStatus::Completed, now)
        .unwrap();

    // Project view, Tag view, and Flagged view all agree on the exact 4 filter tiers!
    for (label, next_v, avail_v, rem_v, all_v) in [
        (
            "project",
            storage
                .list_project_tasks_filtered(proj.id, TaskViewFilter::NextOnly, now)
                .unwrap(),
            storage
                .list_project_tasks_filtered(proj.id, TaskViewFilter::AvailableOnly, now)
                .unwrap(),
            storage
                .list_project_tasks_filtered(proj.id, TaskViewFilter::Remaining, now)
                .unwrap(),
            storage
                .list_project_tasks_filtered(proj.id, TaskViewFilter::All, now)
                .unwrap(),
        ),
        (
            "tag",
            storage
                .list_tag_tasks_filtered(tag.id, TaskViewFilter::NextOnly, now)
                .unwrap(),
            storage
                .list_tag_tasks_filtered(tag.id, TaskViewFilter::AvailableOnly, now)
                .unwrap(),
            storage
                .list_tag_tasks_filtered(tag.id, TaskViewFilter::Remaining, now)
                .unwrap(),
            storage
                .list_tag_tasks_filtered(tag.id, TaskViewFilter::All, now)
                .unwrap(),
        ),
        (
            "flagged",
            storage
                .list_flagged_tasks_filtered(TaskViewFilter::NextOnly, now)
                .unwrap(),
            storage
                .list_flagged_tasks_filtered(TaskViewFilter::AvailableOnly, now)
                .unwrap(),
            storage
                .list_flagged_tasks_filtered(TaskViewFilter::Remaining, now)
                .unwrap(),
            storage
                .list_flagged_tasks_filtered(TaskViewFilter::All, now)
                .unwrap(),
        ),
    ] {
        assert_eq!(
            next_v.iter().map(|v| v.task.id).collect::<Vec<_>>(),
            vec![t1.id],
            "{label} NextOnly"
        );
        assert_eq!(
            avail_v.iter().map(|v| v.task.id).collect::<Vec<_>>(),
            vec![t1.id, t2.id],
            "{label} AvailableOnly"
        );
        assert_eq!(
            rem_v.iter().map(|v| v.task.id).collect::<Vec<_>>(),
            vec![t1.id, t2.id, t3.id],
            "{label} Remaining"
        );
        assert_eq!(
            all_v.iter().map(|v| v.task.id).collect::<Vec<_>>(),
            vec![t1.id, t2.id, t3.id, t4.id],
            "{label} All"
        );
    }

    // Inbox filter test: available vs deferred vs dropped
    let i1 = storage
        .create_task(CreateTaskInput {
            title: "收件箱可执行".into(),
            ..Default::default()
        })
        .unwrap();
    let i2 = storage
        .create_task(CreateTaskInput {
            title: "收件箱推迟".into(),
            defer_at: Some(normalize_defer_at("2026-12-12").unwrap()),
            ..Default::default()
        })
        .unwrap();
    let i3 = storage
        .create_task(CreateTaskInput {
            title: "收件箱放弃".into(),
            ..Default::default()
        })
        .unwrap();
    storage
        .set_task_status_at(i3.id, TaskLifecycleStatus::Dropped, now)
        .unwrap();

    assert_eq!(
        storage
            .list_inbox_tasks_filtered(TaskViewFilter::AvailableOnly, now)
            .unwrap()
            .iter()
            .map(|v| v.task.id)
            .collect::<Vec<_>>(),
        vec![i1.id]
    );
    assert_eq!(
        storage
            .list_inbox_tasks_filtered(TaskViewFilter::Remaining, now)
            .unwrap()
            .iter()
            .map(|v| v.task.id)
            .collect::<Vec<_>>(),
        vec![i1.id, i2.id]
    );
    assert_eq!(
        storage
            .list_inbox_tasks_filtered(TaskViewFilter::All, now)
            .unwrap()
            .iter()
            .map(|v| v.task.id)
            .collect::<Vec<_>>(),
        vec![i1.id, i2.id, i3.id]
    );
}

#[test]
fn task_detail_matches_list_view_orthogonal_state_in_sequential_and_tag_views() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);

    let tag = storage
        .create_tag(CreateTagInput {
            title: "深度工作".into(),
            ..Default::default()
        })
        .unwrap();
    let proj = storage
        .create_project(CreateProjectInput {
            title: "核心论文".into(),
            project_type: ProjectType::Sequential,
            ..Default::default()
        })
        .unwrap();
    let t1 = storage
        .create_task(CreateTaskInput {
            title: "写实验部分".into(),
            project_id: Some(proj.id),
            ..Default::default()
        })
        .unwrap();
    let t2 = storage
        .create_task(CreateTaskInput {
            title: "润色结论".into(),
            project_id: Some(proj.id),
            tag_ids: vec![tag.id],
            ..Default::default()
        })
        .unwrap();

    // Even when queried in isolation via Tag view or get_task_detail_at, t2 knows t1 is ahead of it!
    let tag_views = storage
        .list_tag_tasks_filtered(tag.id, TaskViewFilter::Remaining, now)
        .unwrap();
    assert_eq!(tag_views.len(), 1);
    assert_eq!(tag_views[0].task.id, t2.id);
    assert_eq!(tag_views[0].availability, TaskAvailability::Blocked);
    assert_eq!(
        tag_views[0].block_reason,
        Some(BlockReason::SequentialOrder)
    );

    let detail = storage.get_task_detail_at(t2.id, now).unwrap().unwrap();
    assert_eq!(detail, tag_views[0]);

    let t1_detail = storage.get_task_detail_at(t1.id, now).unwrap().unwrap();
    assert_eq!(t1_detail.availability, TaskAvailability::Available);
    assert!(t1_detail.is_next_action);
}

#[test]
fn indent_and_outdent_tasks_preserve_order_depth_and_enforce_limits() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);

    let proj = storage
        .create_project(CreateProjectInput {
            title: "层级整理".into(),
            ..Default::default()
        })
        .unwrap();
    let a = storage
        .create_task(CreateTaskInput {
            title: "A".into(),
            project_id: Some(proj.id),
            ..Default::default()
        })
        .unwrap();
    let b = storage
        .create_task(CreateTaskInput {
            title: "B".into(),
            project_id: Some(proj.id),
            ..Default::default()
        })
        .unwrap();
    let c = storage
        .create_task(CreateTaskInput {
            title: "C".into(),
            project_id: Some(proj.id),
            ..Default::default()
        })
        .unwrap();

    // First task cannot be indented; top-level task cannot be outdented.
    assert!(matches!(
        storage.indent_task(a.id),
        Err(CoreError::Validation(_))
    ));
    assert!(matches!(
        storage.outdent_task(a.id),
        Err(CoreError::Validation(_))
    ));

    // Indent B under A -> A(depth 0), B(depth 1), C(depth 0).
    let b_indented = storage.indent_task(b.id).unwrap();
    assert_eq!(b_indented.parent_task_id, Some(a.id));

    let after_indent = storage
        .list_project_tasks_filtered(proj.id, TaskViewFilter::Remaining, now)
        .unwrap();
    assert_eq!(
        after_indent
            .iter()
            .map(|v| (v.task.id, v.depth))
            .collect::<Vec<_>>(),
        vec![(a.id, 0), (b.id, 1), (c.id, 0)]
    );

    // Outdent B -> returns to top-level immediately between A and C!
    let b_outdented = storage.outdent_task(b.id).unwrap();
    assert_eq!(b_outdented.parent_task_id, None);

    let after_outdent = storage
        .list_project_tasks_filtered(proj.id, TaskViewFilter::Remaining, now)
        .unwrap();
    assert_eq!(
        after_outdent
            .iter()
            .map(|v| (v.task.id, v.depth))
            .collect::<Vec<_>>(),
        vec![(a.id, 0), (b.id, 0), (c.id, 0)]
    );
}

// ===========================================================================
// 3. F-24 Project Auto-Complete
// ===========================================================================

#[test]
fn auto_complete_triggers_when_last_task_completed_in_parallel_and_sequential_projects() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);

    for ptype in [ProjectType::Parallel, ProjectType::Sequential] {
        let proj = storage
            .create_project(CreateProjectInput {
                title: format!("自动完成-{ptype}"),
                project_type: ptype,
                auto_complete: true,
                ..Default::default()
            })
            .unwrap();
        let t1 = storage
            .create_task(CreateTaskInput {
                title: "任务1".into(),
                project_id: Some(proj.id),
                ..Default::default()
            })
            .unwrap();
        let t2 = storage
            .create_task(CreateTaskInput {
                title: "任务2".into(),
                project_id: Some(proj.id),
                ..Default::default()
            })
            .unwrap();

        // Completing first of two tasks must NOT auto-complete the project.
        let r1 = storage
            .set_task_status_at(t1.id, TaskLifecycleStatus::Completed, now)
            .unwrap();
        assert!(r1.auto_completed_project.is_none());
        assert_eq!(
            storage.get_project(proj.id).unwrap().unwrap().status,
            ProjectStatus::Active
        );

        // Completing the final task auto-completes the project atomically!
        let r2 = storage
            .set_task_status_at(t2.id, TaskLifecycleStatus::Completed, now)
            .unwrap();
        let done_proj = r2
            .auto_completed_project
            .expect("project must auto-complete when last task finishes");
        assert_eq!(done_proj.id, proj.id);
        assert_eq!(done_proj.status, ProjectStatus::Completed);
        assert!(done_proj.completed_at.is_some());
        assert!(done_proj.dropped_at.is_none());
        assert!(done_proj.modified_at > proj.modified_at);

        let reloaded = storage.get_project(proj.id).unwrap().unwrap();
        assert_eq!(reloaded.status, ProjectStatus::Completed);
        assert_eq!(reloaded.completed_at, done_proj.completed_at);
    }
}

#[test]
fn auto_complete_never_triggers_for_single_actions_or_disabled_or_on_hold_or_drop() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);

    // 1. SingleActions NEVER auto-completes even when auto_complete == true!
    let single = storage
        .create_project(CreateProjectInput {
            title: "杂项清单".into(),
            project_type: ProjectType::SingleActions,
            auto_complete: true,
            ..Default::default()
        })
        .unwrap();
    let st = storage
        .create_task(CreateTaskInput {
            title: "唯一杂务".into(),
            project_id: Some(single.id),
            ..Default::default()
        })
        .unwrap();
    let res_single = storage
        .set_task_status_at(st.id, TaskLifecycleStatus::Completed, now)
        .unwrap();
    assert!(res_single.auto_completed_project.is_none());
    assert_eq!(
        storage.get_project(single.id).unwrap().unwrap().status,
        ProjectStatus::Active
    );

    // 2. auto_complete == false does not auto-complete.
    let manual = storage
        .create_project(CreateProjectInput {
            title: "手动完成项目".into(),
            auto_complete: false,
            ..Default::default()
        })
        .unwrap();
    let mt = storage
        .create_task(CreateTaskInput {
            title: "唯一任务".into(),
            project_id: Some(manual.id),
            ..Default::default()
        })
        .unwrap();
    assert!(
        storage
            .set_task_status_at(mt.id, TaskLifecycleStatus::Completed, now)
            .unwrap()
            .auto_completed_project
            .is_none()
    );
    assert_eq!(
        storage.get_project(manual.id).unwrap().unwrap().status,
        ProjectStatus::Active
    );

    // 3. Dropping the last task does not auto-complete.
    let drop_proj = storage
        .create_project(CreateProjectInput {
            title: "放弃末任务项目".into(),
            auto_complete: true,
            ..Default::default()
        })
        .unwrap();
    let dt_task = storage
        .create_task(CreateTaskInput {
            title: "被放弃的唯一任务".into(),
            project_id: Some(drop_proj.id),
            ..Default::default()
        })
        .unwrap();
    assert!(
        storage
            .set_task_status_at(dt_task.id, TaskLifecycleStatus::Dropped, now)
            .unwrap()
            .auto_completed_project
            .is_none()
    );
    assert_eq!(
        storage.get_project(drop_proj.id).unwrap().unwrap().status,
        ProjectStatus::Active
    );

    // 4. OnHold project with auto_complete == true does not auto-complete.
    let hold_proj = storage
        .create_project(CreateProjectInput {
            title: "搁置自动完成项目".into(),
            auto_complete: true,
            ..Default::default()
        })
        .unwrap();
    storage
        .update_project(
            hold_proj.id,
            UpdateProjectInput {
                status: Some(ProjectStatus::OnHold),
                ..Default::default()
            },
        )
        .unwrap();
    let ht = storage
        .create_task(CreateTaskInput {
            title: "搁置中的任务".into(),
            project_id: Some(hold_proj.id),
            ..Default::default()
        })
        .unwrap();
    assert!(
        storage
            .set_task_status_at(ht.id, TaskLifecycleStatus::Completed, now)
            .unwrap()
            .auto_completed_project
            .is_none()
    );
    assert_eq!(
        storage.get_project(hold_proj.id).unwrap().unwrap().status,
        ProjectStatus::OnHold
    );
}

#[test]
fn auto_complete_does_not_trigger_when_repeating_task_spawns_next_occurrence() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);

    let proj = storage
        .create_project(CreateProjectInput {
            title: "周报项目".into(),
            project_type: ProjectType::Sequential,
            auto_complete: true,
            ..Default::default()
        })
        .unwrap();
    let weekly_task = storage
        .create_task(CreateTaskInput {
            title: "提交周报".into(),
            project_id: Some(proj.id),
            due_at: Some(normalize_due_at("2026-12-04T18:00").unwrap()),
            repeat_rule: Some(
                RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Weeks, 1).unwrap(),
            ),
            ..Default::default()
        })
        .unwrap();

    let outcome = storage
        .set_task_status_at(weekly_task.id, TaskLifecycleStatus::Completed, now)
        .unwrap();
    assert!(outcome.spawned_next_task.is_some());
    assert!(
        outcome.auto_completed_project.is_none(),
        "project must stay Active when repeating task spawns a new Active occurrence"
    );
    assert_eq!(
        storage.get_project(proj.id).unwrap().unwrap().status,
        ProjectStatus::Active
    );
}

// ===========================================================================
// 4. Repeat Rules Engine (F-42 Fixed Schedule & F-43 After Completion)
// ===========================================================================

#[test]
fn repeat_fixed_schedule_daily_spawns_new_uuid_inherits_tags_and_skips_overdue_storm() {
    let mut storage = Storage::open_in_memory().unwrap();
    let tag_a = storage
        .create_tag(CreateTagInput {
            title: "习惯".into(),
            ..Default::default()
        })
        .unwrap();
    let tag_b = storage
        .create_tag(CreateTagInput {
            title: "晨间".into(),
            ..Default::default()
        })
        .unwrap();
    let proj = storage
        .create_project(CreateProjectInput {
            title: "每日例行".into(),
            ..Default::default()
        })
        .unwrap();

    let orig = storage
        .create_task(CreateTaskInput {
            title: "英语听力 20 分钟".into(),
            note: Some("精听一段播客".into()),
            project_id: Some(proj.id),
            defer_at: Some(normalize_defer_at("2026-12-01T07:00").unwrap()),
            due_at: Some(normalize_due_at("2026-12-01T21:00").unwrap()),
            flagged: true,
            estimated_minutes: Some(20),
            repeat_rule: Some(
                RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Days, 1).unwrap(),
            ),
            tag_ids: vec![tag_a.id, tag_b.id],
            ..Default::default()
        })
        .unwrap();

    // Complete 10 days late on Dec 11 at 22:00: must spawn ONE future occurrence on Dec 12!
    let res = storage
        .set_task_status_at(
            orig.id,
            TaskLifecycleStatus::Completed,
            dt(2026, 12, 11, 22, 0),
        )
        .unwrap();
    assert!(res.task.completed_at.is_some());
    let next = res
        .spawned_next_task
        .expect("repeating task must spawn next occurrence");

    assert_ne!(next.task.id, orig.id, "spawned task must get a fresh UUID");
    assert_eq!(next.task.title, orig.title);
    assert_eq!(next.task.note, orig.note);
    assert_eq!(next.task.project_id, orig.project_id);
    assert_eq!(next.task.estimated_minutes, Some(20));
    assert!(next.task.flagged);
    assert_eq!(next.task.lifecycle_status(), TaskLifecycleStatus::Active);
    assert_eq!(
        next.task.defer_at.as_ref().map(|d| d.as_str()),
        Some("2026-12-12T07:00")
    );
    assert_eq!(
        next.task.due_at.as_ref().map(|d| d.as_str()),
        Some("2026-12-12T21:00")
    );
    assert_eq!(
        next.tags.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![tag_a.id, tag_b.id]
    );
    assert!(next.task.sort_key > orig.sort_key);

    // Only 2 total tasks exist in project (1 completed + 1 active), zero overdue storm!
    let all_in_proj = storage
        .list_project_tasks_filtered(proj.id, TaskViewFilter::All, dt(2026, 12, 11, 22, 0))
        .unwrap();
    assert_eq!(all_in_proj.len(), 2);
}

#[test]
fn repeat_fixed_schedule_weekly_weekdays_advances_across_multiple_selected_days() {
    let mut storage = Storage::open_in_memory().unwrap();
    let rule = RepeatRule::weekly_on(
        RepeatAnchor::FixedSchedule,
        1,
        [RepeatWeekday::Mon, RepeatWeekday::Wed, RepeatWeekday::Fri],
    )
    .unwrap();
    assert_eq!(rule.summary_zh(), "每 1 周（周一、周三、周五）· 固定周期");

    // Start on Mon 2026-12-07
    let t1 = storage
        .create_task(CreateTaskInput {
            title: "健身房训练".into(),
            due_at: Some(normalize_due_at("2026-12-07T20:00").unwrap()),
            repeat_rule: Some(rule),
            ..Default::default()
        })
        .unwrap();

    // Mon -> Wed 2026-12-09
    let r1 = storage
        .set_task_status_at(
            t1.id,
            TaskLifecycleStatus::Completed,
            dt(2026, 12, 7, 19, 0),
        )
        .unwrap();
    let t2 = r1.spawned_next_task.unwrap();
    assert_eq!(
        t2.task.due_at.as_ref().unwrap().as_str(),
        "2026-12-09T20:00"
    );

    // Wed -> Fri 2026-12-11
    let r2 = storage
        .set_task_status_at(
            t2.task.id,
            TaskLifecycleStatus::Completed,
            dt(2026, 12, 9, 19, 0),
        )
        .unwrap();
    let t3 = r2.spawned_next_task.unwrap();
    assert_eq!(
        t3.task.due_at.as_ref().unwrap().as_str(),
        "2026-12-11T20:00"
    );

    // Fri -> next Mon 2026-12-14
    let r3 = storage
        .set_task_status_at(
            t3.task.id,
            TaskLifecycleStatus::Completed,
            dt(2026, 12, 11, 19, 0),
        )
        .unwrap();
    let t4 = r3.spawned_next_task.unwrap();
    assert_eq!(
        t4.task.due_at.as_ref().unwrap().as_str(),
        "2026-12-14T20:00"
    );
}

#[test]
fn repeat_fixed_schedule_monthly_31st_and_leap_day_do_not_drift_across_persisted_completions() {
    let mut storage = Storage::open_in_memory().unwrap();

    // Common year 2026: Jan 31 -> Feb 28 -> Mar 31 (stored in SQLite between steps!).
    let t_jan = storage
        .create_task(CreateTaskInput {
            title: "月末对账".into(),
            due_at: Some(normalize_due_at("2026-01-31T23:59").unwrap()),
            repeat_rule: Some(
                RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Months, 1).unwrap(),
            ),
            ..Default::default()
        })
        .unwrap();

    let t_feb = storage
        .set_task_status_at(
            t_jan.id,
            TaskLifecycleStatus::Completed,
            dt(2026, 1, 31, 15, 0),
        )
        .unwrap()
        .spawned_next_task
        .unwrap();
    assert_eq!(
        t_feb.task.due_at.as_ref().unwrap().as_str(),
        "2026-02-28T23:59"
    );
    assert_eq!(
        t_feb.task.repeat_rule.as_ref().unwrap().anchor_day,
        Some(31)
    );

    let t_mar = storage
        .set_task_status_at(
            t_feb.task.id,
            TaskLifecycleStatus::Completed,
            dt(2026, 2, 28, 15, 0),
        )
        .unwrap()
        .spawned_next_task
        .unwrap();
    assert_eq!(
        t_mar.task.due_at.as_ref().unwrap().as_str(),
        "2026-03-31T23:59"
    );

    // Leap year 2028: Jan 31 -> Feb 29 -> Mar 31.
    let t_leap_jan = storage
        .create_task(CreateTaskInput {
            title: "闰年月末检查".into(),
            due_at: Some(normalize_due_at("2028-01-31T23:59").unwrap()),
            repeat_rule: Some(
                RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Months, 1).unwrap(),
            ),
            ..Default::default()
        })
        .unwrap();
    let t_leap_feb = storage
        .set_task_status_at(
            t_leap_jan.id,
            TaskLifecycleStatus::Completed,
            dt(2028, 1, 31, 12, 0),
        )
        .unwrap()
        .spawned_next_task
        .unwrap();
    assert_eq!(
        t_leap_feb.task.due_at.as_ref().unwrap().as_str(),
        "2028-02-29T23:59"
    );
    let t_leap_mar = storage
        .set_task_status_at(
            t_leap_feb.task.id,
            TaskLifecycleStatus::Completed,
            dt(2028, 2, 29, 12, 0),
        )
        .unwrap()
        .spawned_next_task
        .unwrap();
    assert_eq!(
        t_leap_mar.task.due_at.as_ref().unwrap().as_str(),
        "2028-03-31T23:59"
    );
}

#[test]
fn repeat_after_completion_anchors_on_completion_date_and_preserves_defer_due_span() {
    let mut storage = Storage::open_in_memory().unwrap();
    let rule = RepeatRule::new(RepeatAnchor::AfterCompletion, RepeatUnit::Days, 3).unwrap();
    assert_eq!(rule.summary_zh(), "完成后每 3 天");

    let task = storage
        .create_task(CreateTaskInput {
            title: "给绿植浇水".into(),
            defer_at: Some(normalize_defer_at("2026-12-01T08:00").unwrap()),
            due_at: Some(normalize_due_at("2026-12-02T20:00").unwrap()),
            repeat_rule: Some(rule),
            ..Default::default()
        })
        .unwrap();

    // Completed on Dec 5 -> next defer Dec 8 08:00, next due Dec 9 20:00.
    let next = storage
        .set_task_status_at(
            task.id,
            TaskLifecycleStatus::Completed,
            dt(2026, 12, 5, 11, 0),
        )
        .unwrap()
        .spawned_next_task
        .unwrap();
    assert_eq!(
        next.task.defer_at.as_ref().unwrap().as_str(),
        "2026-12-08T08:00"
    );
    assert_eq!(
        next.task.due_at.as_ref().unwrap().as_str(),
        "2026-12-09T20:00"
    );
}

#[test]
fn skip_repeating_occurrence_drops_current_and_spawns_next_while_plain_drop_stops_series() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);

    let non_repeat = storage
        .create_task(CreateTaskInput {
            title: "普通任务".into(),
            ..Default::default()
        })
        .unwrap();
    assert!(matches!(
        storage.skip_repeating_occurrence_at(non_repeat.id, now),
        Err(CoreError::Validation(_))
    ));

    let tag = storage
        .create_tag(CreateTagInput {
            title: "例会".into(),
            ..Default::default()
        })
        .unwrap();
    let rep = storage
        .create_task(CreateTaskInput {
            title: "周会同步".into(),
            due_at: Some(normalize_due_at("2026-12-04T15:00").unwrap()),
            repeat_rule: Some(
                RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Weeks, 1).unwrap(),
            ),
            tag_ids: vec![tag.id],
            ..Default::default()
        })
        .unwrap();

    // Skip this occurrence: old instance becomes Dropped, new instance spawns for Dec 11!
    let skipped = storage.skip_repeating_occurrence_at(rep.id, now).unwrap();
    assert_eq!(
        skipped.task.lifecycle_status(),
        TaskLifecycleStatus::Dropped
    );
    let next = skipped
        .spawned_next_task
        .expect("skip must spawn next occurrence");
    assert_ne!(next.task.id, rep.id);
    assert_eq!(
        next.task.due_at.as_ref().unwrap().as_str(),
        "2026-12-11T15:00"
    );
    assert_eq!(next.tags.len(), 1);
    assert_eq!(next.tags[0].id, tag.id);

    // Plain Dropped stops the series permanently (no new occurrence spawned!).
    let stopped = storage
        .set_task_status_at(
            next.task.id,
            TaskLifecycleStatus::Dropped,
            dt(2026, 12, 11, 9, 0),
        )
        .unwrap();
    assert!(stopped.spawned_next_task.is_none());
    assert!(
        storage
            .list_inbox_tasks_filtered(TaskViewFilter::Remaining, dt(2026, 12, 11, 9, 0))
            .unwrap()
            .into_iter()
            .all(|v| v.task.title != "周会同步")
    );
}

#[test]
fn completing_already_completed_repeating_task_is_idempotent_without_duplicate_spawn() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);

    let rep = storage
        .create_task(CreateTaskInput {
            title: "每日打卡".into(),
            due_at: Some(normalize_due_at("2026-12-04").unwrap()),
            repeat_rule: Some(
                RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Days, 1).unwrap(),
            ),
            ..Default::default()
        })
        .unwrap();

    let first = storage
        .set_task_status_at(rep.id, TaskLifecycleStatus::Completed, now)
        .unwrap();
    assert!(first.spawned_next_task.is_some());

    // Calling Completed again on the already-completed original must NOT spawn another copy.
    let second = storage
        .set_task_status_at(rep.id, TaskLifecycleStatus::Completed, now)
        .unwrap();
    assert!(second.spawned_next_task.is_none());
    assert_eq!(storage.list_inbox_tasks(true).unwrap().len(), 2);
}

// ===========================================================================
// 5. Forecast View (F-51)
// ===========================================================================

#[test]
fn forecast_view_buckets_overdue_daily_horizon_future_and_dual_date_tasks() {
    let mut storage = Storage::open_in_memory().unwrap();
    let today = date(2026, 12, 4);
    let now = dt(2026, 12, 4, 10, 0);

    let t_overdue = storage
        .create_task(CreateTaskInput {
            title: "已逾期任务".into(),
            due_at: Some(normalize_due_at("2026-12-02").unwrap()),
            ..Default::default()
        })
        .unwrap();
    let t_today_overdue_time = storage
        .create_task(CreateTaskInput {
            title: "今早9点已逾期".into(),
            due_at: Some(normalize_due_at("2026-12-04T09:00").unwrap()),
            ..Default::default()
        })
        .unwrap();
    let t_same_day_dual = storage
        .create_task(CreateTaskInput {
            title: "今日推迟且今日截止".into(),
            defer_at: Some(normalize_defer_at("2026-12-04T08:00").unwrap()),
            due_at: Some(normalize_due_at("2026-12-04T18:00").unwrap()),
            ..Default::default()
        })
        .unwrap();
    let t_split_dual = storage
        .create_task(CreateTaskInput {
            title: "明天生效下周截止".into(),
            defer_at: Some(normalize_defer_at("2026-12-05").unwrap()),
            due_at: Some(normalize_due_at("2026-12-08").unwrap()),
            ..Default::default()
        })
        .unwrap();
    let t_future = storage
        .create_task(CreateTaskInput {
            title: "远期截止".into(),
            due_at: Some(normalize_due_at("2026-12-25").unwrap()),
            ..Default::default()
        })
        .unwrap();
    let _t_past_defer_only = storage
        .create_task(CreateTaskInput {
            title: "过去推迟无截止".into(),
            defer_at: Some(normalize_defer_at("2026-12-01").unwrap()),
            ..Default::default()
        })
        .unwrap();

    let forecast = storage
        .get_forecast_view(
            today,
            DEFAULT_FORECAST_HORIZON_DAYS,
            TaskViewFilter::Remaining,
            now,
        )
        .unwrap();

    assert_eq!(forecast.today, today);
    assert_eq!(forecast.days.len(), DEFAULT_FORECAST_HORIZON_DAYS as usize);
    assert!(forecast.days[0].is_today);
    assert!(!forecast.days[1].is_today);

    // Past overdue contains both Dec 2 and today's 09:00 deadline (NOT past-defer-only!).
    assert_eq!(
        forecast
            .past_overdue
            .iter()
            .map(|i| i.task.task.id)
            .collect::<Vec<_>>(),
        vec![t_overdue.id, t_today_overdue_time.id]
    );

    // Day 0 (Dec 4): coalesced DeferredAndDue item increments BOTH due_count and deferred_count.
    assert_eq!(forecast.days[0].due_count, 1);
    assert_eq!(forecast.days[0].deferred_count, 1);
    assert_eq!(forecast.days[0].items.len(), 1);
    assert_eq!(forecast.days[0].items[0].task.task.id, t_same_day_dual.id);
    assert_eq!(
        forecast.days[0].items[0].kind,
        ForecastEntryKind::DeferredAndDue
    );

    // Day 1 (Dec 5): t_split_dual appears as DeferredAvailable.
    assert_eq!(forecast.days[1].deferred_count, 1);
    assert_eq!(forecast.days[1].due_count, 0);
    assert_eq!(forecast.days[1].items[0].task.task.id, t_split_dual.id);
    assert_eq!(
        forecast.days[1].items[0].kind,
        ForecastEntryKind::DeferredAvailable
    );

    // Day 4 (Dec 8): t_split_dual appears as Due.
    assert_eq!(forecast.days[4].due_count, 1);
    assert_eq!(forecast.days[4].deferred_count, 0);
    assert_eq!(forecast.days[4].items[0].task.task.id, t_split_dual.id);
    assert_eq!(forecast.days[4].items[0].kind, ForecastEntryKind::Due);

    // Future (> Dec 17): t_future.
    assert_eq!(forecast.future.len(), 1);
    assert_eq!(forecast.future[0].task.task.id, t_future.id);
}

#[test]
fn forecast_view_respects_status_filters_and_excludes_closed_tasks_from_overdue() {
    let mut storage = Storage::open_in_memory().unwrap();
    let today = date(2026, 12, 4);
    let now = dt(2026, 12, 4, 10, 0);

    let dropped_past = storage
        .create_task(CreateTaskInput {
            title: "已放弃的过期任务".into(),
            due_at: Some(normalize_due_at("2026-12-01").unwrap()),
            ..Default::default()
        })
        .unwrap();
    storage
        .set_task_status_at(dropped_past.id, TaskLifecycleStatus::Dropped, now)
        .unwrap();

    let deferred_tomorrow = storage
        .create_task(CreateTaskInput {
            title: "明天才解锁的任务".into(),
            defer_at: Some(normalize_defer_at("2026-12-05").unwrap()),
            due_at: Some(normalize_due_at("2026-12-06").unwrap()),
            ..Default::default()
        })
        .unwrap();

    // Even under TaskViewFilter::All, dropped past tasks must NOT appear in `past_overdue`.
    let all_forecast = storage
        .get_forecast_view(today, 7, TaskViewFilter::All, now)
        .unwrap();
    assert!(all_forecast.past_overdue.is_empty());

    // Under AvailableOnly, future-deferred tasks are hidden.
    let avail_forecast = storage
        .get_forecast_view(today, 7, TaskViewFilter::AvailableOnly, now)
        .unwrap();
    assert!(avail_forecast.days.iter().all(|b| b.items.is_empty()));

    // Under Remaining, `deferred_tomorrow` appears on Dec 5 (DeferredAvailable) and Dec 6 (Due).
    let rem_forecast = storage
        .get_forecast_view(today, 7, TaskViewFilter::Remaining, now)
        .unwrap();
    assert_eq!(
        rem_forecast.days[1].items[0].task.task.id,
        deferred_tomorrow.id
    );
    assert_eq!(
        rem_forecast.days[2].items[0].task.task.id,
        deferred_tomorrow.id
    );
}

#[test]
fn forecast_workspace_count_tracks_overdue_and_due_today_excluding_closed_and_on_hold() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);
    let now_utc = UtcTimestamp::parse("2026-12-04T02:00:00.000Z")
        .unwrap()
        .to_datetime();

    let active_proj = storage
        .create_project(CreateProjectInput {
            title: "活跃项目".into(),
            due_at: Some(normalize_due_at("2026-12-04").unwrap()),
            ..Default::default()
        })
        .unwrap();
    let hold_proj = storage
        .create_project(CreateProjectInput {
            title: "搁置项目".into(),
            due_at: Some(normalize_due_at("2026-12-01").unwrap()),
            ..Default::default()
        })
        .unwrap();
    storage
        .update_project(
            hold_proj.id,
            UpdateProjectInput {
                status: Some(ProjectStatus::OnHold),
                ..Default::default()
            },
        )
        .unwrap();

    // 1. Overdue inbox task (counts!)
    storage
        .create_task(CreateTaskInput {
            title: "昨日逾期".into(),
            due_at: Some(normalize_due_at("2026-12-03").unwrap()),
            ..Default::default()
        })
        .unwrap();
    // 2. Task inheriting today's due from active_proj (counts!)
    storage
        .create_task(CreateTaskInput {
            title: "今日截止继承".into(),
            project_id: Some(active_proj.id),
            ..Default::default()
        })
        .unwrap();
    // 3. Tomorrow's task (does NOT count!)
    storage
        .create_task(CreateTaskInput {
            title: "明日截止".into(),
            due_at: Some(normalize_due_at("2026-12-05").unwrap()),
            ..Default::default()
        })
        .unwrap();
    // 4. Overdue task inside OnHold project: included under Remaining (matching Forecast view),
    //    excluded under AvailableOnly / NextOnly!
    storage
        .create_task(CreateTaskInput {
            title: "搁置中逾期".into(),
            project_id: Some(hold_proj.id),
            ..Default::default()
        })
        .unwrap();

    let counts_remaining = storage.get_workspace_counts_at(now, now_utc).unwrap();
    let forecast_remaining = storage
        .get_forecast_view(
            now.date(),
            DEFAULT_FORECAST_HORIZON_DAYS,
            TaskViewFilter::Remaining,
            now,
        )
        .unwrap();
    let forecast_remaining_urgent =
        (forecast_remaining.past_overdue.len() + forecast_remaining.days[0].due_count) as u64;
    assert_eq!(counts_remaining.forecast_due_tasks, 3);
    assert_eq!(
        counts_remaining.forecast_due_tasks,
        forecast_remaining_urgent
    );

    let counts_available = storage
        .get_workspace_counts_filtered_at(now, now_utc, TaskViewFilter::AvailableOnly)
        .unwrap();
    let forecast_available = storage
        .get_forecast_view(
            now.date(),
            DEFAULT_FORECAST_HORIZON_DAYS,
            TaskViewFilter::AvailableOnly,
            now,
        )
        .unwrap();
    let forecast_available_urgent =
        (forecast_available.past_overdue.len() + forecast_available.days[0].due_count) as u64;
    assert_eq!(counts_available.forecast_due_tasks, 2);
    assert_eq!(
        counts_available.forecast_due_tasks,
        forecast_available_urgent
    );
}

// ===========================================================================
// 6. Periodic Review Queue (F-52)
// ===========================================================================

#[test]
fn review_queue_includes_active_and_on_hold_excludes_closed_and_reports_next_action_health() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now_local = dt(2026, 12, 20, 10, 0);

    let folder = storage
        .create_folder(CreateFolderInput {
            title: "工作领域".into(),
            ..Default::default()
        })
        .unwrap();

    let p_active_with_next = storage
        .create_project(CreateProjectInput {
            title: "有下一步的项目".into(),
            folder_id: Some(folder.id),
            project_type: ProjectType::Sequential,
            review_interval_days: Some(7),
            ..Default::default()
        })
        .unwrap();
    storage
        .create_task(CreateTaskInput {
            title: "下一步行动".into(),
            project_id: Some(p_active_with_next.id),
            ..Default::default()
        })
        .unwrap();

    let p_active_no_next = storage
        .create_project(CreateProjectInput {
            title: "缺少下一步的项目".into(),
            review_interval_days: Some(3),
            ..Default::default()
        })
        .unwrap();
    // Only has a deferred task -> remaining=1, available=0, has_next_action=false!
    storage
        .create_task(CreateTaskInput {
            title: "推迟到下个月".into(),
            project_id: Some(p_active_no_next.id),
            defer_at: Some(normalize_defer_at("2027-01-10").unwrap()),
            ..Default::default()
        })
        .unwrap();

    let p_on_hold = storage
        .create_project(CreateProjectInput {
            title: "搁置观察项目".into(),
            review_interval_days: Some(5),
            ..Default::default()
        })
        .unwrap();
    storage
        .update_project(
            p_on_hold.id,
            UpdateProjectInput {
                status: Some(ProjectStatus::OnHold),
                ..Default::default()
            },
        )
        .unwrap();

    let p_completed = storage
        .create_project(CreateProjectInput {
            title: "已完成项目".into(),
            ..Default::default()
        })
        .unwrap();
    storage
        .update_project(
            p_completed.id,
            UpdateProjectInput {
                status: Some(ProjectStatus::Completed),
                ..Default::default()
            },
        )
        .unwrap();

    let p_dropped = storage
        .create_project(CreateProjectInput {
            title: "已放弃项目".into(),
            ..Default::default()
        })
        .unwrap();
    storage
        .update_project(
            p_dropped.id,
            UpdateProjectInput {
                status: Some(ProjectStatus::Dropped),
                ..Default::default()
            },
        )
        .unwrap();

    // Set explicit past `last_reviewed_at` timestamps to verify exact due ordering!
    let base_utc = UtcTimestamp::parse("2026-12-01T00:00:00.000Z").unwrap();
    for pid in [p_active_with_next.id, p_active_no_next.id, p_on_hold.id] {
        storage
            .mark_project_reviewed_at(pid, base_utc.clone())
            .unwrap();
    }

    // Check at Dec 10 UTC: all 3 open projects are due! Order by next_review_at ASC:
    // p_active_no_next (Dec 4), p_on_hold (Dec 6), p_active_with_next (Dec 8).
    let check_utc = UtcTimestamp::parse("2026-12-10T00:00:00.000Z")
        .unwrap()
        .to_datetime();
    let due_queue = storage
        .list_review_projects_at(true, now_local, check_utc)
        .unwrap();
    assert_eq!(
        due_queue.iter().map(|r| r.project.id).collect::<Vec<_>>(),
        vec![p_active_no_next.id, p_on_hold.id, p_active_with_next.id]
    );

    // Health checks & folder context!
    assert_eq!(due_queue[0].remaining_task_count, 1);
    assert_eq!(due_queue[0].available_task_count, 0);
    assert!(!due_queue[0].has_next_action);

    assert_eq!(due_queue[1].project.status, ProjectStatus::OnHold);
    assert!(!due_queue[1].has_next_action);

    assert_eq!(due_queue[2].folder_title.as_deref(), Some("工作领域"));
    assert_eq!(due_queue[2].available_task_count, 1);
    assert_eq!(due_queue[2].next_action_count, 1);
    assert!(due_queue[2].has_next_action);

    // Completed & Dropped projects never enter even when `only_due == false`.
    let all_review = storage
        .list_review_projects_at(false, now_local, check_utc)
        .unwrap();
    assert_eq!(all_review.len(), 3);
    assert!(all_review.iter().all(|r| !r.project.status.is_closed()));
}

#[test]
fn mark_project_reviewed_and_update_interval_update_queue_and_workspace_counts() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now_local = dt(2026, 12, 10, 10, 0);
    let dec_1 = UtcTimestamp::parse("2026-12-01T00:00:00.000Z").unwrap();
    let dec_10 = UtcTimestamp::parse("2026-12-10T00:00:00.000Z").unwrap();

    let p = storage
        .create_project(CreateProjectInput {
            title: "季度规划".into(),
            review_interval_days: Some(7),
            ..Default::default()
        })
        .unwrap();
    storage
        .mark_project_reviewed_at(p.id, dec_1.clone())
        .unwrap();

    // Due at Dec 10 (next_review_at = Dec 8).
    assert_eq!(
        storage
            .get_workspace_counts_at(now_local, dec_10.to_datetime())
            .unwrap()
            .due_review_projects,
        1
    );

    // Mark reviewed at Dec 10 -> next review shifts to Dec 17 -> due count drops to 0!
    let reviewed = storage
        .mark_project_reviewed_at(p.id, dec_10.clone())
        .unwrap();
    assert_eq!(reviewed.last_reviewed_at, Some(dec_10.clone()));
    assert_eq!(
        storage
            .get_workspace_counts_at(now_local, dec_10.to_datetime())
            .unwrap()
            .due_review_projects,
        0
    );
    assert!(
        storage
            .list_review_projects_at(true, now_local, dec_10.to_datetime())
            .unwrap()
            .is_empty()
    );

    // Shorten review_interval_days to 2 -> due at Dec 12!
    storage
        .update_project(
            p.id,
            UpdateProjectInput {
                review_interval_days: Some(Some(2)),
                ..Default::default()
            },
        )
        .unwrap();
    let dec_12 = dec_10.to_datetime() + TimeDelta::days(2);
    assert_eq!(
        storage
            .get_workspace_counts_at(now_local, dec_12)
            .unwrap()
            .due_review_projects,
        1
    );
}

// ===========================================================================
// 7. Cross-View Global Search (F-54) & Scale
// ===========================================================================

#[test]
fn search_workspace_matches_cjk_and_multi_token_across_tasks_projects_tags_and_folders() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);

    let folder = storage
        .create_folder(CreateFolderInput {
            title: "研发中心".into(),
            ..Default::default()
        })
        .unwrap();
    let proj = storage
        .create_project(CreateProjectInput {
            title: "Fovea 内核升级".into(),
            note: Some("包含状态推导与重复引擎".into()),
            folder_id: Some(folder.id),
            ..Default::default()
        })
        .unwrap();
    let tag_rust = storage
        .create_tag(CreateTagInput {
            title: "Rust核心".into(),
            ..Default::default()
        })
        .unwrap();
    let t_match = storage
        .create_task(CreateTaskInput {
            title: "实现重复规则单测".into(),
            note: Some("覆盖月末防漂移与闰年".into()),
            project_id: Some(proj.id),
            tag_ids: vec![tag_rust.id],
            ..Default::default()
        })
        .unwrap();
    let t_deferred = storage
        .create_task(CreateTaskInput {
            title: "未来重复规则调研".into(),
            project_id: Some(proj.id),
            defer_at: Some(normalize_defer_at("2026-12-20").unwrap()),
            ..Default::default()
        })
        .unwrap();

    // Empty/whitespace returns empty results.
    let empty = storage
        .search_workspace("   ", TaskViewFilter::Remaining, now)
        .unwrap();
    assert!(empty.tasks.is_empty() && empty.projects.is_empty() && empty.tags.is_empty());

    // Multi-token AND across task title + tag name + project name (case-insensitive!).
    let multi = storage
        .search_workspace("单测 rust fovea", TaskViewFilter::Remaining, now)
        .unwrap();
    assert_eq!(multi.tasks.len(), 1);
    assert_eq!(multi.tasks[0].task.id, t_match.id);

    // Project matched by folder title + project note!
    let proj_hit = storage
        .search_workspace("研发 状态推导", TaskViewFilter::Remaining, now)
        .unwrap();
    assert_eq!(proj_hit.projects.len(), 1);
    assert_eq!(proj_hit.projects[0].summary.project.id, proj.id);
    assert_eq!(
        proj_hit.projects[0].folder_title.as_deref(),
        Some("研发中心")
    );

    // Tag hit (case-insensitive English + Chinese).
    let tag_hit = storage
        .search_workspace("RUST核心", TaskViewFilter::Remaining, now)
        .unwrap();
    assert_eq!(tag_hit.tags.len(), 1);
    assert_eq!(tag_hit.tags[0].tag.id, tag_rust.id);

    // Status filter respected in search: AvailableOnly excludes `t_deferred`, Remaining includes both.
    let rem_search = storage
        .search_workspace("重复规则", TaskViewFilter::Remaining, now)
        .unwrap();
    assert_eq!(
        rem_search
            .tasks
            .iter()
            .map(|v| v.task.id)
            .collect::<Vec<_>>(),
        vec![t_match.id, t_deferred.id]
    );
    let avail_search = storage
        .search_workspace("重复规则", TaskViewFilter::AvailableOnly, now)
        .unwrap();
    assert_eq!(
        avail_search
            .tasks
            .iter()
            .map(|v| v.task.id)
            .collect::<Vec<_>>(),
        vec![t_match.id]
    );
}

#[test]
fn search_workspace_scales_across_5000_tasks_with_zero_n_plus_one() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);
    let ts = UtcTimestamp::parse("2026-12-04T00:00:00.000Z").unwrap();

    let proj = storage
        .create_project(CreateProjectInput {
            title: "大规模基准项目".into(),
            ..Default::default()
        })
        .unwrap();

    // Bulk-insert 5,000 tasks inside a single transaction.
    {
        let tx = storage.connection_mut().transaction().unwrap();
        let mut stmt = tx
            .prepare(
                "INSERT INTO tasks (id, title, note, project_id, order_mode, sort_key, flagged, created_at, modified_at)
                 VALUES (?1, ?2, ?3, ?4, 'parallel', ?5, 0, ?6, ?6)",
            )
            .unwrap();
        let keys = fovea_core::generate_n_sort_keys_between(None, None, 5_000).unwrap();
        for (i, key) in keys.iter().enumerate() {
            let title = if i == 4_242 {
                "特殊中文目标：里程碑验收报告".to_string()
            } else {
                format!("常规待办任务 #{i}")
            };
            let note = if i == 4_242 {
                Some("包含 Fovea v0.2 搜索性能验证".to_string())
            } else {
                None
            };
            stmt.execute((
                Uuid::new_v4().to_string(),
                title,
                note.as_deref(),
                proj.id.to_string(),
                key,
                ts.as_str(),
            ))
            .unwrap();
        }
        drop(stmt);
        tx.commit().unwrap();
    }

    let start = Instant::now();
    let results = storage
        .search_workspace("里程碑 FOVEA", TaskViewFilter::AvailableOnly, now)
        .unwrap();
    let elapsed = start.elapsed();

    assert_eq!(results.tasks.len(), 1);
    assert_eq!(results.tasks[0].task.title, "特殊中文目标：里程碑验收报告");
    assert!(
        elapsed.as_secs() < 2,
        "5,000-task workspace search should complete quickly, took {elapsed:?}"
    );
}

// ===========================================================================
// 8. Local Due Notifications & Persistent Deduplication (F-60)
// ===========================================================================

#[test]
fn due_notifications_detect_due_soon_and_overdue_deduplicate_across_reopen_and_escalate() {
    let dir = TempDirGuard::new("due-notify");
    let db_path = dir.path().join("notify.db");

    let t_soon_id: Uuid;
    let t_due_id: Uuid;

    {
        let mut storage = Storage::open(&db_path).unwrap();
        let t_soon = storage
            .create_task(CreateTaskInput {
                title: "明天截止的方案".into(),
                due_at: Some(normalize_due_at("2026-12-05T18:00").unwrap()),
                ..Default::default()
            })
            .unwrap();
        let t_due = storage
            .create_task(CreateTaskInput {
                title: "已到期的审批".into(),
                due_at: Some(normalize_due_at("2026-12-04T09:00").unwrap()),
                ..Default::default()
            })
            .unwrap();
        t_soon_id = t_soon.id;
        t_due_id = t_due.id;

        // First poll at Dec 4 10:00 emits both: t_due (DueOrOverdue) and t_soon (DueSoon).
        let first = storage
            .poll_due_notifications(dt(2026, 12, 4, 10, 0))
            .unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].task_id, t_due_id);
        assert_eq!(first[0].kind, DueNotificationKind::DueOrOverdue);
        assert_eq!(first[1].task_id, t_soon_id);
        assert_eq!(first[1].kind, DueNotificationKind::DueSoon);

        // Second poll at Dec 4 10:05 emits NOTHING (deduplicated!).
        assert!(
            storage
                .poll_due_notifications(dt(2026, 12, 4, 10, 5))
                .unwrap()
                .is_empty()
        );
    }

    // Reopen database from disk (simulating app restart): still zero duplicate spam!
    let mut reopened = Storage::open(&db_path).unwrap();
    assert!(
        reopened
            .poll_due_notifications(dt(2026, 12, 4, 12, 0))
            .unwrap()
            .is_empty()
    );

    // When `t_soon` crosses its actual due time (Dec 5 18:00), it escalates ONCE to DueOrOverdue!
    let escalated = reopened
        .poll_due_notifications(dt(2026, 12, 5, 18, 0))
        .unwrap();
    assert_eq!(escalated.len(), 1);
    assert_eq!(escalated[0].task_id, t_soon_id);
    assert_eq!(escalated[0].kind, DueNotificationKind::DueOrOverdue);

    // Subsequent poll after escalation emits nothing again.
    assert!(
        reopened
            .poll_due_notifications(dt(2026, 12, 5, 18, 5))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn due_notifications_retrigger_on_reschedule_and_ignore_closed_or_on_hold_tasks() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);

    let hold_proj = storage
        .create_project(CreateProjectInput {
            title: "搁置项目".into(),
            ..Default::default()
        })
        .unwrap();
    storage
        .update_project(
            hold_proj.id,
            UpdateProjectInput {
                status: Some(ProjectStatus::OnHold),
                ..Default::default()
            },
        )
        .unwrap();

    // Ignored: overdue task in OnHold project.
    storage
        .create_task(CreateTaskInput {
            title: "搁置中任务".into(),
            project_id: Some(hold_proj.id),
            due_at: Some(normalize_due_at("2026-12-01").unwrap()),
            ..Default::default()
        })
        .unwrap();

    // Ignored: dropped overdue task.
    let dropped = storage
        .create_task(CreateTaskInput {
            title: "放弃任务".into(),
            due_at: Some(normalize_due_at("2026-12-01").unwrap()),
            ..Default::default()
        })
        .unwrap();
    storage
        .set_task_status_at(dropped.id, TaskLifecycleStatus::Dropped, now)
        .unwrap();

    // Active task due today at 09:00.
    let active = storage
        .create_task(CreateTaskInput {
            title: "重要汇报".into(),
            due_at: Some(normalize_due_at("2026-12-04T09:00").unwrap()),
            ..Default::default()
        })
        .unwrap();

    // Peek + acknowledge flow works without double-firing.
    let peeked = storage.peek_due_notifications(now).unwrap();
    assert_eq!(peeked.len(), 1);
    assert_eq!(peeked[0].task_id, active.id);

    let fps: Vec<String> = peeked.iter().map(|n| n.fingerprint.clone()).collect();
    storage.acknowledge_due_notifications(&fps).unwrap();
    assert!(storage.peek_due_notifications(now).unwrap().is_empty());

    // Reschedule `active` to Dec 10 09:00 -> fires freshly when Dec 10 arrives!
    storage
        .update_task(
            active.id,
            UpdateTaskInput {
                due_at: Some(Some(normalize_due_at("2026-12-10T09:00").unwrap())),
                ..Default::default()
            },
        )
        .unwrap();
    let rescheduled = storage
        .poll_due_notifications(dt(2026, 12, 10, 9, 0))
        .unwrap();
    assert_eq!(rescheduled.len(), 1);
    assert_eq!(rescheduled[0].task_id, active.id);
    assert_eq!(rescheduled[0].effective_due_at.as_str(), "2026-12-10T09:00");
}
