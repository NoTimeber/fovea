use std::ffi::c_void;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{NaiveDate, NaiveDateTime};
use fovea_core::{
    CoreError, CreateFolderInput, CreateProjectInput, CreateTagInput, CreateTaskInput,
    DEFAULT_FORECAST_HORIZON_DAYS, DueNotificationKind, ProjectStatus, ProjectType, RepeatAnchor,
    RepeatRule, RepeatUnit, RepeatWeekday, SETTING_NOTIFIED_DUE_FINGERPRINTS, Storage,
    TaskAvailability, TaskLifecycleStatus, TaskViewFilter, UpdateProjectInput, UpdateTaskInput,
    UtcTimestamp, matches_search_tokens, normalize_defer_at, normalize_due_at,
};
use rusqlite::{Connection, ffi};
use uuid::Uuid;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("fovea-fix-{prefix}-{}", Uuid::new_v4()));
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

// ===========================================================================
// 1. [P1 #1] Legacy v1 RRULE & Dirty repeat_rule Tolerance
// ===========================================================================

#[test]
fn v1_upgrade_parses_legacy_ical_rrule_and_tolerates_corrupted_repeat_rule_strings() {
    let dir = TempDirGuard::new("v1-rrule");
    let db_path = dir.path().join("legacy_rrule.db");
    let created = UtcTimestamp::parse("2026-11-01T08:00:00.000Z").unwrap();
    let rrule_task_id = Uuid::new_v4();
    let after_rrule_task_id = Uuid::new_v4();
    let dirty_task_id = Uuid::new_v4();

    {
        let conn = Connection::open(&db_path).expect("open raw v1 db");
        conn.execute_batch(include_str!(
            "../src/storage/migrations/0001_initial_schema.sql"
        ))
        .expect("apply v1 schema");
        conn.pragma_update(None, "user_version", 1u32)
            .expect("set user_version=1");

        conn.execute(
            "INSERT INTO tasks (
                id, title, sort_key, repeat_rule, created_at, modified_at
             ) VALUES (?1, '旧版每周一例会', 'a0', 'FREQ=WEEKLY;BYDAY=MO', ?2, ?2)",
            (rrule_task_id.to_string(), created.as_str()),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tasks (
                id, title, sort_key, repeat_rule, created_at, modified_at
             ) VALUES (?1, '旧版完成后重复', 'a1', 'RRULE:freq=daily;interval=3;fovea_mode=after_completion', ?2, ?2)",
            (after_rrule_task_id.to_string(), created.as_str()),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tasks (
                id, title, sort_key, repeat_rule, created_at, modified_at
             ) VALUES (?1, '脏数据遗留任务', 'a2', 'NOT_JSON_AND_NOT_RRULE!!!', ?2, ?2)",
            (dirty_task_id.to_string(), created.as_str()),
        )
        .unwrap();
    }

    // Opening and querying the upgraded workspace must NEVER fail.
    let storage = Storage::open(&db_path).expect("upgraded workspace must open cleanly");
    let inbox = storage.list_inbox_tasks(true).expect("list inbox tasks");
    assert_eq!(inbox.len(), 3);

    let rrule_task = storage.get_task(rrule_task_id).unwrap().unwrap();
    assert_eq!(
        rrule_task.repeat_rule,
        Some(RepeatRule::weekly_on(RepeatAnchor::FixedSchedule, 1, [RepeatWeekday::Mon]).unwrap())
    );

    let after_task = storage.get_task(after_rrule_task_id).unwrap().unwrap();
    assert_eq!(
        after_task.repeat_rule,
        Some(RepeatRule::new(RepeatAnchor::AfterCompletion, RepeatUnit::Days, 3).unwrap())
    );

    // Unrecognized legacy garbage degrades safely to `None`.
    let dirty_task = storage.get_task(dirty_task_id).unwrap().unwrap();
    assert_eq!(dirty_task.repeat_rule, None);

    // Even if invalid text is injected directly into SQLite after migration, reads still never fail.
    let injected_id = Uuid::new_v4();
    storage
        .connection()
        .execute(
            "INSERT INTO tasks (id, title, sort_key, repeat_rule, created_at, modified_at)
             VALUES (?1, '运行时脏数据', 'a3', '{broken json', ?2, ?2)",
            (injected_id.to_string(), created.as_str()),
        )
        .unwrap();
    let injected = storage.get_task(injected_id).unwrap().unwrap();
    assert_eq!(injected.repeat_rule, None);
    assert_eq!(storage.list_inbox_tasks(true).unwrap().len(), 4);

    // Verify strict parse_str vs lossy from_persisted_lossy.
    assert!(matches!(
        RepeatRule::parse_str("NOT_JSON_AND_NOT_RRULE"),
        Err(CoreError::Validation(_))
    ));
    assert_eq!(
        RepeatRule::from_persisted_lossy("NOT_JSON_AND_NOT_RRULE"),
        None
    );
    assert_eq!(
        RepeatRule::parse_str("FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,TH").unwrap(),
        RepeatRule::weekly_on(
            RepeatAnchor::FixedSchedule,
            2,
            [RepeatWeekday::Mon, RepeatWeekday::Thu]
        )
        .unwrap()
    );
}

// ===========================================================================
// 2. [P2 #11] Transactional Atomicity of set_task_status_at & skip_repeating_occurrence_at
// ===========================================================================

#[test]
fn set_task_status_and_skip_roll_back_atomically_when_container_hydration_fails() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);

    let repeating = storage
        .create_task(CreateTaskInput {
            title: "每日同步".into(),
            due_at: Some(normalize_due_at("2026-12-04T18:00").unwrap()),
            repeat_rule: Some(
                RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Days, 1).unwrap(),
            ),
            ..Default::default()
        })
        .unwrap();

    // Insert a sibling in the same container (Inbox) and corrupt its `due_at` directly in SQLite
    // so hydrating the container returns `Err(CoreError::Storage(_))`.
    let corrupt_sibling = storage
        .create_task(CreateTaskInput {
            title: "损坏兄弟".into(),
            ..Default::default()
        })
        .unwrap();
    storage
        .connection()
        .execute(
            "UPDATE tasks SET due_at = 'INVALID-DATE' WHERE id = ?1",
            [corrupt_sibling.id.to_string()],
        )
        .unwrap();

    // 1. Completing `repeating` must fail AND roll back completely (no half-committed completion or spawn).
    let complete_res =
        storage.set_task_status_at(repeating.id, TaskLifecycleStatus::Completed, now);
    assert!(complete_res.is_err());

    let (completed_at, dropped_at, spawned_next): (Option<String>, Option<String>, Option<String>) =
        storage
            .connection()
            .query_row(
                "SELECT completed_at, dropped_at, spawned_next_task_id FROM tasks WHERE id = ?1",
                [repeating.id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
    assert!(
        completed_at.is_none(),
        "rolled-back task must remain Active"
    );
    assert!(dropped_at.is_none());
    assert!(spawned_next.is_none());

    let total_tasks: i64 = storage
        .connection()
        .query_row("SELECT COUNT(*) FROM tasks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        total_tasks, 2,
        "no orphan spawned task may survive rollback"
    );

    // 2. Skipping `repeating` must also fail AND roll back completely.
    let skip_res = storage.skip_repeating_occurrence_at(repeating.id, now);
    assert!(skip_res.is_err());

    let (completed_at2, dropped_at2, spawned_next2): (
        Option<String>,
        Option<String>,
        Option<String>,
    ) = storage
        .connection()
        .query_row(
            "SELECT completed_at, dropped_at, spawned_next_task_id FROM tasks WHERE id = ?1",
            [repeating.id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert!(completed_at2.is_none());
    assert!(dropped_at2.is_none(), "rolled-back skip must remain Active");
    assert!(spawned_next2.is_none());

    let total_tasks_after_skip: i64 = storage
        .connection()
        .query_row("SELECT COUNT(*) FROM tasks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(total_tasks_after_skip, 2);
}

// ===========================================================================
// 3. [P2 #8] Reopening & Re-completing Repeating Task Never Forks Series
// ===========================================================================

#[test]
fn reopening_and_recompleting_repeating_task_does_not_fork_duplicate_series() {
    let mut storage = Storage::open_in_memory().unwrap();
    let day1 = dt(2026, 12, 4, 10, 0);
    let day2 = dt(2026, 12, 5, 10, 0);

    let a = storage
        .create_task(CreateTaskInput {
            title: "每日复盘".into(),
            due_at: Some(normalize_due_at("2026-12-04T20:00").unwrap()),
            repeat_rule: Some(
                RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Days, 1).unwrap(),
            ),
            ..Default::default()
        })
        .unwrap();

    // Case 1: Complete A -> spawns B (untouched Active). Reopen A -> soft-deletes B. Re-complete A -> single B2!
    let res1 = storage
        .set_task_status_at(a.id, TaskLifecycleStatus::Completed, day1)
        .unwrap();
    let b = res1
        .spawned_next_task
        .expect("first completion must spawn B");
    assert_eq!(storage.list_inbox_tasks(false).unwrap().len(), 1);

    // Reopen A to Active: untouched B is soft-deleted, only A remains active.
    storage
        .set_task_status_at(a.id, TaskLifecycleStatus::Active, day1)
        .unwrap();
    assert!(
        storage.get_task(b.task.id).unwrap().is_none(),
        "untouched auto-spawned successor B must be soft-deleted on reopen"
    );
    let remaining_after_reopen = storage.list_inbox_tasks(false).unwrap();
    assert_eq!(remaining_after_reopen.len(), 1);
    assert_eq!(remaining_after_reopen[0].task.id, a.id);

    // Complete A again: spawns a single unique successor B2 (no fork!).
    let res2 = storage
        .set_task_status_at(a.id, TaskLifecycleStatus::Completed, day1)
        .unwrap();
    let b2 = res2
        .spawned_next_task
        .expect("re-completing after untouched rollback spawns single fresh B2");
    assert_ne!(b2.task.id, b.task.id);
    assert_eq!(storage.list_inbox_tasks(false).unwrap().len(), 1);
    assert_eq!(storage.list_inbox_tasks(true).unwrap().len(), 2);

    // Case 2: Advance B2 -> spawns C. Now reopen A and re-complete A -> MUST preserve B2 & C and NOT spawn B3!
    let res_b2 = storage
        .set_task_status_at(b2.task.id, TaskLifecycleStatus::Completed, day2)
        .unwrap();
    let c = res_b2
        .spawned_next_task
        .expect("completing B2 must spawn C");

    storage
        .set_task_status_at(a.id, TaskLifecycleStatus::Active, day2)
        .unwrap();
    assert!(
        storage.get_task(b2.task.id).unwrap().is_some(),
        "completed successor B2 must NOT be deleted when A is reopened"
    );
    assert!(storage.get_task(c.task.id).unwrap().is_some());

    // Re-completing A now must NOT fork a second successor!
    let res_recomplete = storage
        .set_task_status_at(a.id, TaskLifecycleStatus::Completed, day2)
        .unwrap();
    assert!(
        res_recomplete.spawned_next_task.is_none(),
        "re-completing A whose lineage already advanced must not fork"
    );
    assert_eq!(storage.list_inbox_tasks(false).unwrap().len(), 1);
    assert_eq!(
        storage.list_inbox_tasks(false).unwrap()[0].task.id,
        c.task.id
    );
    assert_eq!(storage.list_inbox_tasks(true).unwrap().len(), 3);

    // Reopening A and calling skip_repeating_occurrence_at must also NOT fork!
    storage
        .set_task_status_at(a.id, TaskLifecycleStatus::Active, day2)
        .unwrap();
    let res_skip = storage.skip_repeating_occurrence_at(a.id, day2).unwrap();
    assert!(res_skip.spawned_next_task.is_none());
    assert_eq!(storage.list_inbox_tasks(false).unwrap().len(), 1);
}

#[test]
fn existing_v2_database_without_spawned_next_task_id_column_upgrades_idempotently() {
    let dir = TempDirGuard::new("existing-v2");
    let db_path = dir.path().join("pre_fix_v2.db");

    {
        // Construct a database that already has `user_version = 2` and `projects.auto_complete`,
        // but does NOT yet have `tasks.spawned_next_task_id`.
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(include_str!(
            "../src/storage/migrations/0001_initial_schema.sql"
        ))
        .unwrap();
        conn.execute_batch(
            "ALTER TABLE projects
             ADD COLUMN auto_complete INTEGER NOT NULL DEFAULT 0 CHECK (auto_complete IN (0, 1));",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 2u32).unwrap();
    }

    let mut storage = Storage::open(&db_path).expect("opening existing v2 DB must backfill column");
    let cols: Vec<String> = {
        let mut stmt = storage
            .connection()
            .prepare("PRAGMA table_info(tasks)")
            .unwrap();
        stmt.query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert!(cols.iter().any(|c| c == "spawned_next_task_id"));

    // Verify repeat lineage works seamlessly on the upgraded DB.
    let now = dt(2026, 12, 4, 9, 0);
    let t = storage
        .create_task(CreateTaskInput {
            title: "升级后重复任务".into(),
            due_at: Some(normalize_due_at("2026-12-04").unwrap()),
            repeat_rule: Some(
                RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Days, 1).unwrap(),
            ),
            ..Default::default()
        })
        .unwrap();
    let first = storage
        .set_task_status_at(t.id, TaskLifecycleStatus::Completed, now)
        .unwrap();
    assert!(first.spawned_next_task.is_some());
    storage
        .set_task_status_at(t.id, TaskLifecycleStatus::Active, now)
        .unwrap();
    let second = storage
        .set_task_status_at(t.id, TaskLifecycleStatus::Completed, now)
        .unwrap();
    assert!(second.spawned_next_task.is_some());
    assert_eq!(storage.list_inbox_tasks(false).unwrap().len(), 1);
}

// ===========================================================================
// 4. [P2 #9] AfterCompletion Weekly Interval + Selected Weekdays
// ===========================================================================

#[test]
fn after_completion_weekly_with_weekdays_honors_full_week_interval() {
    // Case 1: Completed Mon 2026-12-07, "AfterCompletion every 2 weeks (Thu)" -> Thu 2026-12-24 (17 days).
    let rule_thu =
        RepeatRule::weekly_on(RepeatAnchor::AfterCompletion, 2, [RepeatWeekday::Thu]).unwrap();
    let due = normalize_due_at("2026-12-07T18:00").unwrap();
    let next1 = rule_thu
        .compute_next_schedule(None, Some(&due), dt(2026, 12, 7, 10, 0))
        .unwrap();
    assert_eq!(next1.due_at.as_ref().unwrap().as_str(), "2026-12-24T18:00");

    // Case 2: Completed Thu 2026-12-10, "AfterCompletion every 2 weeks (Thu)" -> Thu 2026-12-24 (14 days).
    let next2 = rule_thu
        .compute_next_schedule(None, Some(&due), dt(2026, 12, 10, 10, 0))
        .unwrap();
    assert_eq!(next2.due_at.as_ref().unwrap().as_str(), "2026-12-24T18:00");

    // Case 3: Completed Mon 2026-12-07, "AfterCompletion every 2 weeks (Mon, Thu)" -> Mon 2026-12-21.
    let rule_mon_thu = RepeatRule::weekly_on(
        RepeatAnchor::AfterCompletion,
        2,
        [RepeatWeekday::Mon, RepeatWeekday::Thu],
    )
    .unwrap();
    let next3 = rule_mon_thu
        .compute_next_schedule(None, Some(&due), dt(2026, 12, 7, 10, 0))
        .unwrap();
    assert_eq!(next3.due_at.as_ref().unwrap().as_str(), "2026-12-21T18:00");

    // Case 4: Wrap-around: Completed Fri 2026-12-11, "AfterCompletion every 2 weeks (Mon)" -> Mon 2026-12-28.
    let rule_mon =
        RepeatRule::weekly_on(RepeatAnchor::AfterCompletion, 2, [RepeatWeekday::Mon]).unwrap();
    let next4 = rule_mon
        .compute_next_schedule(None, Some(&due), dt(2026, 12, 11, 10, 0))
        .unwrap();
    assert_eq!(next4.due_at.as_ref().unwrap().as_str(), "2026-12-28T18:00");

    // End-to-end persistence check via Storage::set_task_status_at.
    let mut storage = Storage::open_in_memory().unwrap();
    let t = storage
        .create_task(CreateTaskInput {
            title: "完成后双周周四复盘".into(),
            due_at: Some(normalize_due_at("2026-12-07T18:00").unwrap()),
            repeat_rule: Some(rule_thu),
            ..Default::default()
        })
        .unwrap();
    let outcome = storage
        .set_task_status_at(t.id, TaskLifecycleStatus::Completed, dt(2026, 12, 7, 11, 0))
        .unwrap();
    let spawned = outcome.spawned_next_task.unwrap();
    assert_eq!(
        spawned.task.due_at.as_ref().unwrap().as_str(),
        "2026-12-24T18:00"
    );
}

// ===========================================================================
// 5. [P2 #6] Filtered Indent Skips Completed / Blocked Hidden Siblings
// ===========================================================================

#[test]
fn indent_under_remaining_and_available_filters_skips_hidden_siblings() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);

    let proj = storage
        .create_project(CreateProjectInput {
            title: "层级项目".into(),
            ..Default::default()
        })
        .unwrap();

    let jia = storage
        .create_task(CreateTaskInput {
            title: "甲".into(),
            project_id: Some(proj.id),
            ..Default::default()
        })
        .unwrap();
    let yi = storage
        .create_task(CreateTaskInput {
            title: "乙".into(),
            project_id: Some(proj.id),
            ..Default::default()
        })
        .unwrap();
    let bing = storage
        .create_task(CreateTaskInput {
            title: "丙".into(),
            project_id: Some(proj.id),
            ..Default::default()
        })
        .unwrap();

    // Complete 乙; under Remaining only [甲, 丙] are visible.
    storage
        .set_task_status_at(yi.id, TaskLifecycleStatus::Completed, now)
        .unwrap();

    let indented = storage
        .indent_task_with_filter(bing.id, TaskViewFilter::Remaining, now)
        .unwrap();
    assert_eq!(
        indented.task.parent_task_id,
        Some(jia.id),
        "丙 must skip completed 乙 and attach under visible 甲"
    );
    assert_eq!(indented.depth, 1);

    // Verify 丙 remains visible in Remaining view!
    let remaining = storage
        .list_project_tasks_filtered(proj.id, TaskViewFilter::Remaining, now)
        .unwrap();
    assert_eq!(
        remaining.iter().map(|v| v.task.id).collect::<Vec<_>>(),
        vec![jia.id, bing.id]
    );

    // Outdent 丙 and verify default `indent_task` on Active task ALSO skips completed 乙.
    storage.outdent_task(bing.id).unwrap();
    // Move 丙 back after 乙 first so 乙 sits between 甲 and 丙.
    storage.reorder_task(bing.id, Some(yi.id), None).unwrap();
    let default_indented = storage.indent_task(bing.id).unwrap();
    assert_eq!(default_indented.parent_task_id, Some(jia.id));

    // Under AvailableOnly, indenting skips deferred (Blocked) siblings too.
    let proj2 = storage
        .create_project(CreateProjectInput {
            title: "可用过滤项目".into(),
            ..Default::default()
        })
        .unwrap();
    let a = storage
        .create_task(CreateTaskInput {
            title: "可用A".into(),
            project_id: Some(proj2.id),
            ..Default::default()
        })
        .unwrap();
    let b_deferred = storage
        .create_task(CreateTaskInput {
            title: "推迟B".into(),
            project_id: Some(proj2.id),
            defer_at: Some(normalize_defer_at("2026-12-20").unwrap()),
            ..Default::default()
        })
        .unwrap();
    let c = storage
        .create_task(CreateTaskInput {
            title: "可用C".into(),
            project_id: Some(proj2.id),
            ..Default::default()
        })
        .unwrap();
    let c_indented = storage
        .indent_task_with_filter(c.id, TaskViewFilter::AvailableOnly, now)
        .unwrap();
    assert_eq!(c_indented.task.parent_task_id, Some(a.id));
    assert_ne!(c_indented.task.parent_task_id, Some(b_deferred.id));

    // If the only preceding sibling is completed, indent under Remaining must return Validation error.
    let proj3 = storage
        .create_project(CreateProjectInput {
            title: "无可缩进项目".into(),
            ..Default::default()
        })
        .unwrap();
    let done_first = storage
        .create_task(CreateTaskInput {
            title: "已完成首项".into(),
            project_id: Some(proj3.id),
            ..Default::default()
        })
        .unwrap();
    let active_second = storage
        .create_task(CreateTaskInput {
            title: "活动次项".into(),
            project_id: Some(proj3.id),
            ..Default::default()
        })
        .unwrap();
    storage
        .set_task_status_at(done_first.id, TaskLifecycleStatus::Completed, now)
        .unwrap();
    assert!(matches!(
        storage.indent_task_with_filter(active_second.id, TaskViewFilter::Remaining, now),
        Err(CoreError::Validation(_))
    ));
}

// ===========================================================================
// 6. [P1 #5 & P3 #21] Multi-token Cross-field Search & Full Ancestor Path Matching
// ===========================================================================

#[test]
fn search_workspace_and_in_view_filter_match_full_ancestor_paths_and_multi_tokens() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);

    let root_folder = storage
        .create_folder(CreateFolderInput {
            title: "总部".into(),
            ..Default::default()
        })
        .unwrap();
    let sub_folder = storage
        .create_folder(CreateFolderInput {
            title: "研发".into(),
            parent_folder_id: Some(root_folder.id),
            ..Default::default()
        })
        .unwrap();
    let proj = storage
        .create_project(CreateProjectInput {
            title: "验收".into(),
            folder_id: Some(sub_folder.id),
            ..Default::default()
        })
        .unwrap();
    let tag_finance = storage
        .create_tag(CreateTagInput {
            title: "财务".into(),
            ..Default::default()
        })
        .unwrap();

    let delivery_task = storage
        .create_task(CreateTaskInput {
            title: "交付".into(),
            note: Some("确认最终付款".into()),
            project_id: Some(proj.id),
            tag_ids: vec![tag_finance.id],
            ..Default::default()
        })
        .unwrap();
    let inbox_task = storage
        .create_task(CreateTaskInput {
            title: "验收合同".into(),
            note: Some("提醒付款节点".into()),
            ..Default::default()
        })
        .unwrap();

    // Pure domain helper checks.
    assert!(matches_search_tokens(
        "验收 付款",
        &["验收合同", "提醒付款节点"]
    ));
    assert!(!matches_search_tokens(
        "验收 缺失词",
        &["验收合同", "提醒付款节点"]
    ));
    assert!(matches_search_tokens("   ", &["任意文本"]));

    // P3 #21: "总部 验收" matches project "验收" through its full ancestor folder path "总部 / 研发"!
    let hit_proj = storage
        .search_workspace("总部 验收", TaskViewFilter::Remaining, now)
        .unwrap();
    assert_eq!(hit_proj.projects.len(), 1);
    assert_eq!(hit_proj.projects[0].summary.project.id, proj.id);
    assert_eq!(
        hit_proj.projects[0].folder_title.as_deref(),
        Some("总部 / 研发")
    );

    // P3 #21: "研发 交付" and "总部 交付" both match task "交付" via full project/folder breadcrumb!
    let hit_task_dev = storage
        .search_workspace("研发 交付", TaskViewFilter::Remaining, now)
        .unwrap();
    assert_eq!(hit_task_dev.tasks.len(), 1);
    assert_eq!(hit_task_dev.tasks[0].task.id, delivery_task.id);

    let hit_task_hq = storage
        .search_workspace("总部 交付", TaskViewFilter::Remaining, now)
        .unwrap();
    assert_eq!(hit_task_hq.tasks.len(), 1);
    assert_eq!(hit_task_hq.tasks[0].task.id, delivery_task.id);

    // P1 #5: search_tasks multi-token cross-field ("验收 付款" hits title+note AND project+note).
    let cross_hits = storage.search_tasks("验收 付款", false).unwrap();
    let cross_ids: Vec<Uuid> = cross_hits.iter().map(|v| v.task.id).collect();
    assert!(cross_ids.contains(&inbox_task.id));
    assert!(cross_ids.contains(&delivery_task.id));

    // P1 #5: filter_tasks_by_query strictly scopes to the current view list (Inbox only here).
    let inbox_views = storage
        .list_inbox_tasks_filtered(TaskViewFilter::Remaining, now)
        .unwrap();
    let inbox_filtered = storage
        .filter_tasks_by_query(inbox_views, "验收 付款")
        .unwrap();
    assert_eq!(inbox_filtered.len(), 1);
    assert_eq!(inbox_filtered[0].task.id, inbox_task.id);

    // Project view filtered by ancestor folder + tag + note!
    let proj_views = storage
        .list_project_tasks_filtered(proj.id, TaskViewFilter::Remaining, now)
        .unwrap();
    let proj_filtered = storage
        .filter_tasks_by_query(proj_views, "总部 财务 付款")
        .unwrap();
    assert_eq!(proj_filtered.len(), 1);
    assert_eq!(proj_filtered[0].task.id, delivery_task.id);
}

// ===========================================================================
// 7. [P2 #15] create_project_next_action_at Prepends Ahead of Deferred Tasks
// ===========================================================================

#[test]
fn create_project_next_action_places_new_task_first_and_unblocks_sequential_and_parallel_projects()
{
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);
    let now_utc = chrono::Utc::now();

    // Sequential project with only a future-deferred task -> initially has ZERO next actions!
    let seq_proj = storage
        .create_project(CreateProjectInput {
            title: "顺序验收项目".into(),
            project_type: ProjectType::Sequential,
            ..Default::default()
        })
        .unwrap();
    let deferred = storage
        .create_task(CreateTaskInput {
            title: "下周再做".into(),
            project_id: Some(seq_proj.id),
            defer_at: Some(normalize_defer_at("2026-12-20").unwrap()),
            ..Default::default()
        })
        .unwrap();

    let review_before = storage
        .list_review_projects_at(false, now, now_utc)
        .unwrap();
    let seq_review_before = review_before
        .iter()
        .find(|r| r.project.id == seq_proj.id)
        .unwrap();
    assert!(!seq_review_before.has_next_action);
    assert_eq!(seq_review_before.next_action_count, 0);

    // Inline "Add Next Action" inserts before the deferred task and is immediately executable!
    let created = storage
        .create_project_next_action_at(seq_proj.id, "可以先做", now)
        .unwrap();
    assert_eq!(created.availability, TaskAvailability::Available);
    assert!(created.is_next_action);
    assert_eq!(created.block_reason, None);

    let seq_tasks = storage
        .list_project_tasks_filtered(seq_proj.id, TaskViewFilter::Remaining, now)
        .unwrap();
    assert_eq!(
        seq_tasks.iter().map(|v| v.task.id).collect::<Vec<_>>(),
        vec![created.task.id, deferred.id]
    );

    let review_after = storage
        .list_review_projects_at(false, now, now_utc)
        .unwrap();
    let seq_review_after = review_after
        .iter()
        .find(|r| r.project.id == seq_proj.id)
        .unwrap();
    assert!(seq_review_after.has_next_action);
    assert_eq!(seq_review_after.next_action_count, 1);

    // Parallel project: also immediately gets `is_next_action == true`!
    let par_proj = storage
        .create_project(CreateProjectInput {
            title: "并行项目".into(),
            project_type: ProjectType::Parallel,
            ..Default::default()
        })
        .unwrap();
    storage
        .create_task(CreateTaskInput {
            title: "已有并行项".into(),
            project_id: Some(par_proj.id),
            ..Default::default()
        })
        .unwrap();
    let par_next = storage
        .create_project_next_action_at(par_proj.id, "优先下一步", now)
        .unwrap();
    assert_eq!(par_next.availability, TaskAvailability::Available);
    assert!(par_next.is_next_action);
}

// ===========================================================================
// 8. [P2 #12, #13, #18] Persistent Snooze, Stale Cleanup, & Single-SQL 5k Query
// ===========================================================================

#[test]
fn snooze_due_notification_persists_across_reopen_and_rewakes_after_deadline() {
    let dir = TempDirGuard::new("snooze-due");
    let db_path = dir.path().join("snooze.db");
    let task_id: Uuid;

    {
        let mut storage = Storage::open(&db_path).unwrap();
        let task = storage
            .create_task(CreateTaskInput {
                title: "提交周报".into(),
                due_at: Some(normalize_due_at("2026-12-04T09:00").unwrap()),
                ..Default::default()
            })
            .unwrap();
        task_id = task.id;

        // First poll at 10:00 emits the overdue notification.
        let initial = storage
            .poll_due_notifications(dt(2026, 12, 4, 10, 0))
            .unwrap();
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].task_id, task_id);

        // User snoozes for 15 minutes (until 10:15).
        storage
            .snooze_due_notification(task_id, dt(2026, 12, 4, 10, 15))
            .unwrap();
    }

    // Reopen from disk to prove snooze persists across app restart.
    let mut reopened = Storage::open(&db_path).unwrap();

    // Before snooze expires (10:10): neither peek nor poll returns the task.
    assert!(
        reopened
            .peek_due_notifications(dt(2026, 12, 4, 10, 10))
            .unwrap()
            .is_empty()
    );
    assert!(
        reopened
            .poll_due_notifications(dt(2026, 12, 4, 10, 10))
            .unwrap()
            .is_empty()
    );

    // 16 minutes later (10:16 >= 10:15): peek & poll BOTH re-surface the snoozed task!
    let peeked = reopened
        .peek_due_notifications(dt(2026, 12, 4, 10, 16))
        .unwrap();
    assert_eq!(peeked.len(), 1);
    assert_eq!(peeked[0].task_id, task_id);
    assert_eq!(peeked[0].kind, DueNotificationKind::DueOrOverdue);

    let rewoken = reopened
        .poll_due_notifications(dt(2026, 12, 4, 10, 16))
        .unwrap();
    assert_eq!(rewoken.len(), 1);
    assert_eq!(rewoken[0].task_id, task_id);

    // Next minute (10:17): snooze was consumed, so no duplicate spam.
    assert!(
        reopened
            .poll_due_notifications(dt(2026, 12, 4, 10, 17))
            .unwrap()
            .is_empty()
    );

    // Clearing `due_at` removes stale fingerprints and excludes from bulk active candidates.
    reopened
        .update_task(
            task_id,
            UpdateTaskInput {
                due_at: Some(None),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(
        reopened
            .list_active_due_candidates_at(dt(2026, 12, 4, 10, 18), 2)
            .unwrap()
            .is_empty()
    );
    let stored_fps: String = reopened
        .connection()
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            [SETTING_NOTIFIED_DUE_FINGERPRINTS],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        !stored_fps.contains(&task_id.to_string()),
        "clearing due_at must remove stale fingerprint immediately"
    );
}

unsafe extern "C" fn count_sqlite_stmt_callback(
    _mask: u32,
    ctx: *mut c_void,
    _p: *mut c_void,
    _x: *mut c_void,
) -> i32 {
    if !ctx.is_null() {
        let counter = unsafe { &*(ctx as *const AtomicUsize) };
        counter.fetch_add(1, Ordering::Relaxed);
    }
    0
}

#[test]
fn list_active_due_candidates_queries_5000_tasks_in_one_single_sql_statement() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);
    let created = UtcTimestamp::parse("2026-12-01T00:00:00.000Z").unwrap();

    // Bulk-insert 5,000 active overdue/due-soon tasks + 500 far-future tasks in one transaction.
    {
        let tx = storage.connection_mut().transaction().unwrap();
        let mut stmt = tx
            .prepare(
                "INSERT INTO tasks (id, title, sort_key, due_at, created_at, modified_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            )
            .unwrap();
        for i in 0..5_000usize {
            let due_str = if i % 2 == 0 {
                "2026-12-03T18:00"
            } else {
                "2026-12-05T18:00"
            };
            stmt.execute((
                Uuid::new_v4().to_string(),
                format!("到期任务-{i}"),
                format!("a{i:05}"),
                due_str,
                created.as_str(),
            ))
            .unwrap();
        }
        for i in 0..500usize {
            stmt.execute((
                Uuid::new_v4().to_string(),
                format!("远期任务-{i}"),
                format!("b{i:05}"),
                "2026-12-30T18:00",
                created.as_str(),
            ))
            .unwrap();
        }
        drop(stmt);
        tx.commit().unwrap();
    }

    // Instrument sqlite3_trace_v2 to count exact SQL statements executed by `list_active_due_candidates_at`.
    let stmt_count = AtomicUsize::new(0);
    unsafe {
        ffi::sqlite3_trace_v2(
            storage.connection().handle(),
            ffi::SQLITE_TRACE_STMT,
            Some(count_sqlite_stmt_callback),
            (&stmt_count as *const AtomicUsize)
                .cast_mut()
                .cast::<c_void>(),
        );
    }

    let candidates = storage.list_active_due_candidates_at(now, 2).unwrap();

    unsafe {
        ffi::sqlite3_trace_v2(storage.connection().handle(), 0, None, std::ptr::null_mut());
    }

    assert_eq!(candidates.len(), 5_000);
    assert_eq!(
        stmt_count.load(Ordering::Relaxed),
        1,
        "list_active_due_candidates_at must execute in exactly 1 SQL statement"
    );
}

// ===========================================================================
// 9. [P3 #22] Forecast Badge & View Consistency for OnHold Projects
// ===========================================================================

#[test]
fn on_hold_project_overdue_task_matches_between_forecast_view_and_workspace_counts() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);
    let now_utc = chrono::Utc::now();

    let hold_proj = storage
        .create_project(CreateProjectInput {
            title: "唯一搁置项目".into(),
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
    storage
        .create_task(CreateTaskInput {
            title: "搁置逾期任务".into(),
            project_id: Some(hold_proj.id),
            due_at: Some(normalize_due_at("2026-12-02").unwrap()),
            ..Default::default()
        })
        .unwrap();

    for filter in [
        TaskViewFilter::Remaining,
        TaskViewFilter::All,
        TaskViewFilter::AvailableOnly,
        TaskViewFilter::NextOnly,
    ] {
        let forecast = storage
            .get_forecast_view(now.date(), DEFAULT_FORECAST_HORIZON_DAYS, filter, now)
            .unwrap();
        let expected_urgent = (forecast.past_overdue.len() + forecast.days[0].due_count) as u64;
        let counts = storage
            .get_workspace_counts_filtered_at(now, now_utc, filter)
            .unwrap();
        assert_eq!(
            counts.forecast_due_tasks, expected_urgent,
            "forecast_due_tasks must match forecast view under {filter:?}"
        );
    }

    // Explicit sanity checks on exact numbers: 1 under Remaining/All, 0 under AvailableOnly/NextOnly.
    assert_eq!(
        storage
            .get_workspace_counts_at(now, now_utc)
            .unwrap()
            .forecast_due_tasks,
        1
    );
    assert_eq!(
        storage
            .get_workspace_counts_filtered_at(now, now_utc, TaskViewFilter::AvailableOnly)
            .unwrap()
            .forecast_due_tasks,
        0
    );
    assert_eq!(
        storage
            .get_workspace_counts_filtered_at(now, now_utc, TaskViewFilter::NextOnly)
            .unwrap()
            .forecast_due_tasks,
        0
    );
}

// ===========================================================================
// 10. Protecting Edited or Subtask-Bearing Spawned Next Occurrences on Reopen
// ===========================================================================

#[test]
fn reopening_repeating_task_cleans_untouched_successor_even_with_inherited_tags() {
    let mut storage = Storage::open_in_memory().unwrap();
    let day1 = dt(2026, 12, 4, 10, 0);

    let inherited_tag = storage
        .create_tag(CreateTagInput {
            title: "例行".into(),
            ..Default::default()
        })
        .unwrap();
    let a = storage
        .create_task(CreateTaskInput {
            title: "每日例行检查".into(),
            due_at: Some(normalize_due_at("2026-12-04T18:00").unwrap()),
            repeat_rule: Some(
                RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Days, 1).unwrap(),
            ),
            tag_ids: vec![inherited_tag.id],
            ..Default::default()
        })
        .unwrap();

    // Complete A -> spawns untouched B (with inherited tag, `modified_at == created_at`).
    let res1 = storage
        .set_task_status_at(a.id, TaskLifecycleStatus::Completed, day1)
        .unwrap();
    let b = res1
        .spawned_next_task
        .expect("completing A must spawn next occurrence B");
    assert_eq!(
        b.task.modified_at, b.task.created_at,
        "freshly spawned successor with inherited tags must have modified_at == created_at"
    );
    assert_eq!(b.tags.len(), 1);

    // Reopen A without editing B -> untouched B is soft-deleted cleanly.
    storage
        .set_task_status_at(a.id, TaskLifecycleStatus::Active, day1)
        .unwrap();
    assert!(
        storage.get_task(b.task.id).unwrap().is_none(),
        "untouched auto-spawned successor B must be soft-deleted on reopen"
    );

    // Re-complete A -> only 1 active next occurrence exists.
    let res2 = storage
        .set_task_status_at(a.id, TaskLifecycleStatus::Completed, day1)
        .unwrap();
    let b2 = res2
        .spawned_next_task
        .expect("re-completing A must spawn a single fresh successor B2");
    assert_ne!(b2.task.id, b.task.id);
    let active_inbox = storage.list_inbox_tasks(false).unwrap();
    assert_eq!(active_inbox.len(), 1);
    assert_eq!(active_inbox[0].task.id, b2.task.id);
}

#[test]
fn reopening_repeating_task_preserves_edited_successor_and_subtasks_without_forking() {
    let mut storage = Storage::open_in_memory().unwrap();
    let day1 = dt(2026, 12, 4, 10, 0);

    let a = storage
        .create_task(CreateTaskInput {
            title: "每日站会".into(),
            due_at: Some(normalize_due_at("2026-12-04T10:00").unwrap()),
            repeat_rule: Some(
                RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Days, 1).unwrap(),
            ),
            ..Default::default()
        })
        .unwrap();

    // Complete A -> spawns B.
    let res1 = storage
        .set_task_status_at(a.id, TaskLifecycleStatus::Completed, day1)
        .unwrap();
    let b = res1
        .spawned_next_task
        .expect("completing A must spawn next occurrence B");

    // Edit B's title immediately (even within the same millisecond) and add subtask C under B.
    let edited_b = storage
        .update_task(
            b.task.id,
            UpdateTaskInput {
                title: Some("明日站会（补充议题）".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(
        edited_b.modified_at > edited_b.created_at,
        "update_task must strictly advance modified_at beyond created_at even within 1 ms"
    );
    let c = storage
        .create_task(CreateTaskInput {
            title: "子任务：核对上线清单".into(),
            parent_task_id: Some(b.task.id),
            ..Default::default()
        })
        .unwrap();

    // Reopen A to Active -> B and subtask C MUST NOT be deleted, and A keeps its lineage link.
    storage
        .set_task_status_at(a.id, TaskLifecycleStatus::Active, day1)
        .unwrap();
    let b_after_reopen = storage
        .get_task(b.task.id)
        .unwrap()
        .expect("edited successor B must survive reopening A");
    assert_eq!(b_after_reopen.title, "明日站会（补充议题）");
    let c_after_reopen = storage
        .get_task(c.id)
        .unwrap()
        .expect("subtask C under edited successor B must survive reopening A");
    assert_eq!(c_after_reopen.parent_task_id, Some(b.task.id));

    // Re-complete A -> MUST NOT spawn a 3rd duplicate successor; B and C stay intact!
    let res2 = storage
        .set_task_status_at(a.id, TaskLifecycleStatus::Completed, day1)
        .unwrap();
    assert!(
        res2.spawned_next_task.is_none(),
        "re-completing A when edited successor B still lives must not fork a duplicate occurrence"
    );

    let remaining = storage.list_inbox_tasks(false).unwrap();
    let remaining_ids: Vec<Uuid> = remaining.iter().map(|v| v.task.id).collect();
    assert_eq!(remaining_ids, vec![b.task.id, c.id]);
    assert_eq!(remaining[0].task.title, "明日站会（补充议题）");
    assert_eq!(remaining[1].task.title, "子任务：核对上线清单");

    let all = storage.list_inbox_tasks(true).unwrap();
    assert_eq!(
        all.len(),
        3,
        "All view must contain only A (completed), B (edited), and C (subtask) — no 3rd clone"
    );
    let all_ids: Vec<Uuid> = all.iter().map(|v| v.task.id).collect();
    assert!(all_ids.contains(&a.id));
    assert!(all_ids.contains(&b.task.id));
    assert!(all_ids.contains(&c.id));
}

#[test]
fn reopening_repeating_task_protects_successor_with_subtask_only_or_tag_change() {
    let mut storage = Storage::open_in_memory().unwrap();
    let day1 = dt(2026, 12, 4, 10, 0);

    // 1. Subtask-only protection (B's own fields untouched, only a child task C added under B).
    let a_sub = storage
        .create_task(CreateTaskInput {
            title: "每周整理".into(),
            due_at: Some(normalize_due_at("2026-12-04T18:00").unwrap()),
            repeat_rule: Some(
                RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Weeks, 1).unwrap(),
            ),
            ..Default::default()
        })
        .unwrap();
    let b_sub = storage
        .set_task_status_at(a_sub.id, TaskLifecycleStatus::Completed, day1)
        .unwrap()
        .spawned_next_task
        .unwrap();
    let child_only = storage
        .create_task(CreateTaskInput {
            title: "仅新增子任务".into(),
            parent_task_id: Some(b_sub.task.id),
            ..Default::default()
        })
        .unwrap();

    storage
        .set_task_status_at(a_sub.id, TaskLifecycleStatus::Active, day1)
        .unwrap();
    assert!(
        storage.get_task(b_sub.task.id).unwrap().is_some(),
        "successor with active child task must not be deleted on reopen"
    );
    assert!(storage.get_task(child_only.id).unwrap().is_some());
    assert!(
        storage
            .set_task_status_at(a_sub.id, TaskLifecycleStatus::Completed, day1)
            .unwrap()
            .spawned_next_task
            .is_none()
    );

    // 2. Tag mutation protection (`ensure_and_attach_tag_to_task` / `add_task_tag` / `remove_task_tag`).
    let a_tag = storage
        .create_task(CreateTaskInput {
            title: "每日回顾".into(),
            due_at: Some(normalize_due_at("2026-12-04T18:00").unwrap()),
            repeat_rule: Some(
                RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Days, 1).unwrap(),
            ),
            ..Default::default()
        })
        .unwrap();
    let b_tag = storage
        .set_task_status_at(a_tag.id, TaskLifecycleStatus::Completed, day1)
        .unwrap()
        .spawned_next_task
        .unwrap();
    let attached = storage
        .ensure_and_attach_tag_to_task(b_tag.task.id, "重点关注", None)
        .unwrap();
    let b_tag_after = storage.get_task(b_tag.task.id).unwrap().unwrap();
    assert!(
        b_tag_after.modified_at > b_tag_after.created_at,
        "attaching a tag must strictly advance tasks.modified_at"
    );

    storage
        .set_task_status_at(a_tag.id, TaskLifecycleStatus::Active, day1)
        .unwrap();
    let survived = storage
        .get_task_detail_at(b_tag.task.id, day1)
        .unwrap()
        .expect("successor with user-attached tag must survive reopening A");
    assert_eq!(survived.tags.len(), 1);
    assert_eq!(survived.tags[0].id, attached.id);
    assert!(
        storage
            .set_task_status_at(a_tag.id, TaskLifecycleStatus::Completed, day1)
            .unwrap()
            .spawned_next_task
            .is_none()
    );
}
