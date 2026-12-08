use std::fs;
use std::path::PathBuf;

use chrono::{NaiveDate, NaiveDateTime, TimeDelta};
use fovea_core::{
    CreateProjectInput, CreateTagInput, CreateTaskInput, FloatingLocalDateTime, InheritanceSource,
    ProjectStatus, RepeatAnchor, RepeatRule, RepeatUnit, SCHEMA_VERSION, Storage, TaskAvailability,
    TaskCompletionUndoSnapshot, TaskLifecycleStatus, TaskUrgency, UpdateProjectInput,
    UpdateTagInput, UpdateTaskInput, UtcTimestamp,
};
use rusqlite::Connection;
use uuid::Uuid;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("fovea-v03-{prefix}-{}", Uuid::new_v4()));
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

fn local_dt(raw: &str) -> FloatingLocalDateTime {
    FloatingLocalDateTime::parse_datetime(raw).expect("valid floating local datetime")
}

fn utc(raw: &str) -> UtcTimestamp {
    UtcTimestamp::parse(raw).expect("valid UTC timestamp")
}

// ===========================================================================
// 1. Schema Migration 0003 (v2 -> v3)
// ===========================================================================

#[test]
fn schema_v2_to_v3_migration_adds_five_columns_preserves_data_and_index() {
    let dir = TempDirGuard::new("migrate-v2-v3");
    let db_path = dir.path().join("legacy_v2.db");
    let created = utc("2026-11-10T08:00:00.000Z");
    let proj_id = Uuid::new_v4();
    let task_id = Uuid::new_v4();
    let tag_id = Uuid::new_v4();
    let link_id = Uuid::new_v4();

    {
        let conn = Connection::open(&db_path).expect("open raw v2 db");
        conn.execute_batch(include_str!(
            "../src/storage/migrations/0001_initial_schema.sql"
        ))
        .expect("apply v1 schema");
        conn.execute_batch(include_str!(
            "../src/storage/migrations/0002_v02_schema.sql"
        ))
        .expect("apply v2 schema");
        conn.pragma_update(None, "user_version", 2u32)
            .expect("set user_version=2");

        conn.execute(
            "INSERT INTO projects (
                id, title, sort_key, project_type, status, flagged, auto_complete,
                review_interval_days, last_reviewed_at, created_at, modified_at
             ) VALUES (?1, '旧版项目', 'a0', 'parallel', 'active', 1, 1, 7, ?2, ?2, ?2)",
            (proj_id.to_string(), created.as_str()),
        )
        .expect("insert v2 project");

        conn.execute(
            "INSERT INTO tasks (
                id, title, project_id, order_mode, sort_key, flagged,
                created_at, modified_at
             ) VALUES (?1, '旧版任务', ?2, 'parallel', 'a0', 0, ?3, ?3)",
            (task_id.to_string(), proj_id.to_string(), created.as_str()),
        )
        .expect("insert v2 task");

        conn.execute(
            "INSERT INTO tags (
                id, title, sort_key, status, created_at, modified_at
             ) VALUES (?1, '精力', 'a0', 'active', ?2, ?2)",
            (tag_id.to_string(), created.as_str()),
        )
        .expect("insert v2 tag");

        conn.execute(
            "INSERT INTO task_tags (
                id, task_id, tag_id, sort_key, created_at, modified_at
             ) VALUES (?1, ?2, ?3, 'a0', ?4, ?4)",
            (
                link_id.to_string(),
                task_id.to_string(),
                tag_id.to_string(),
                created.as_str(),
            ),
        )
        .expect("insert v2 task_tag");
    }

    let storage = Storage::open(&db_path).expect("upgrade v2 db to v3");
    assert_eq!(SCHEMA_VERSION, 3);
    assert_eq!(storage.schema_version().unwrap(), 3);

    // Partial index for tasks.planned_at must exist.
    let index_sql: String = storage
        .connection()
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'idx_tasks_planned_active'",
            [],
            |row| row.get(0),
        )
        .expect("idx_tasks_planned_active index must exist");
    assert!(index_sql.contains("planned_at"));
    assert!(index_sql.contains("deleted_at IS NULL"));

    // Existing rows survive with exact defaults for the 5 new columns.
    let proj = storage
        .get_project(proj_id)
        .unwrap()
        .expect("legacy project must survive migration");
    assert_eq!(proj.title, "旧版项目");
    assert!(proj.auto_complete);
    assert_eq!(proj.planned_at, None);
    assert_eq!(proj.next_review_at, None);
    assert_eq!(proj.last_reviewed_at, Some(created.clone()));

    let detail = storage
        .get_task_detail(task_id)
        .unwrap()
        .expect("legacy task must survive migration");
    assert_eq!(detail.task.title, "旧版任务");
    assert_eq!(detail.task.planned_at, None);
    assert_eq!(detail.task.notification_offsets_json, None);
    assert_eq!(detail.effective.effective_planned_at, None);
    assert_eq!(detail.tags.len(), 1);
    assert!(!detail.tags[0].children_mutually_exclusive);

    let tag = storage
        .get_tag(tag_id)
        .unwrap()
        .expect("legacy tag must survive migration");
    assert_eq!(tag.title, "精力");
    assert!(!tag.children_mutually_exclusive);

    // CHECK constraint rejects values outside (0, 1) for children_mutually_exclusive.
    let invalid_check = storage.connection().execute(
        "UPDATE tags SET children_mutually_exclusive = 2 WHERE id = ?1",
        [tag_id.to_string()],
    );
    assert!(invalid_check.is_err());

    // Reopening an already-v3 database is idempotent.
    drop(storage);
    let reopened = Storage::open(&db_path).expect("reopen upgraded v3 db");
    assert_eq!(reopened.schema_version().unwrap(), 3);
}

// ===========================================================================
// 2. planned_at CRUD, inheritance, and non-blocking / non-overdue semantics
// ===========================================================================

#[test]
fn planned_at_inherits_nearest_and_never_triggers_overdue_or_blocking() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 5, 12, 0);

    let proj_planned = local_dt("2026-12-01T09:00"); // past
    let parent_planned = local_dt("2026-12-02T10:30"); // past
    let future_planned = local_dt("2026-12-20T14:00"); // future

    let proj = storage
        .create_project(CreateProjectInput {
            title: "排期项目".into(),
            planned_at: Some(proj_planned.clone()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(proj.planned_at, Some(proj_planned.clone()));

    let task_from_proj = storage
        .create_task(CreateTaskInput {
            title: "继承项目计划日期".into(),
            project_id: Some(proj.id),
            ..Default::default()
        })
        .unwrap();

    let parent_task = storage
        .create_task(CreateTaskInput {
            title: "自带计划日期父任务".into(),
            project_id: Some(proj.id),
            planned_at: Some(parent_planned.clone()),
            ..Default::default()
        })
        .unwrap();

    let child_inherits_parent = storage
        .create_task(CreateTaskInput {
            title: "继承父任务计划日期".into(),
            project_id: Some(proj.id),
            parent_task_id: Some(parent_task.id),
            ..Default::default()
        })
        .unwrap();

    let child_own_future = storage
        .create_task(CreateTaskInput {
            title: "自带未来计划日期子任务".into(),
            project_id: Some(proj.id),
            parent_task_id: Some(parent_task.id),
            planned_at: Some(future_planned.clone()),
            ..Default::default()
        })
        .unwrap();

    // 1. Task without own planned_at inherits from Project.
    let v1 = storage
        .get_task_detail_at(task_from_proj.id, now)
        .unwrap()
        .unwrap();
    assert_eq!(v1.task.planned_at, None);
    assert_eq!(v1.effective.effective_planned_at, Some(proj_planned));
    assert_eq!(
        v1.effective.planned_inheritance_source,
        Some(InheritanceSource::Project)
    );
    assert_eq!(v1.availability, TaskAvailability::Available);
    assert_eq!(v1.block_reason, None);
    assert_eq!(v1.urgency(now), TaskUrgency::None);

    // 2. Child without own planned_at inherits from closest ancestor task (over Project).
    let v2 = storage
        .get_task_detail_at(child_inherits_parent.id, now)
        .unwrap()
        .unwrap();
    assert_eq!(v2.effective.effective_planned_at, Some(parent_planned));
    assert_eq!(
        v2.effective.planned_inheritance_source,
        Some(InheritanceSource::ParentTask)
    );
    assert_eq!(v2.availability, TaskAvailability::Available);
    assert_eq!(v2.urgency(now), TaskUrgency::None);

    // 3. Child with own future planned_at uses its own planned_at and is NOT blocked or urgent.
    let v3 = storage
        .get_task_detail_at(child_own_future.id, now)
        .unwrap()
        .unwrap();
    assert_eq!(v3.task.planned_at, Some(future_planned.clone()));
    assert_eq!(v3.effective.effective_planned_at, Some(future_planned));
    assert_eq!(v3.effective.planned_inheritance_source, None);
    assert_eq!(v3.availability, TaskAvailability::Available);
    assert_eq!(v3.block_reason, None);
    assert_eq!(v3.urgency(now), TaskUrgency::None);

    // 4. Update & clear planned_at on task and project.
    let updated_task = storage
        .update_task(
            child_own_future.id,
            UpdateTaskInput {
                planned_at: Some(None),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(updated_task.planned_at, None);

    let updated_proj = storage
        .update_project(
            proj.id,
            UpdateProjectInput {
                planned_at: Some(None),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(updated_proj.planned_at, None);
    let v1_after = storage
        .get_task_detail_at(task_from_proj.id, now)
        .unwrap()
        .unwrap();
    assert_eq!(v1_after.effective.effective_planned_at, None);
    assert_eq!(v1_after.effective.planned_inheritance_source, None);
}

// ===========================================================================
// 3. Project.next_review_at explicit override & mark_project_reviewed reset
// ===========================================================================

#[test]
fn project_next_review_at_override_takes_precedence_and_resets_on_review() {
    let mut storage = Storage::open_in_memory().unwrap();
    let explicit_early = utc("2026-12-03T08:00:00.000Z");
    let explicit_late = utc("2026-12-25T08:00:00.000Z");

    let proj = storage
        .create_project(CreateProjectInput {
            title: "季度规划".into(),
            review_interval_days: Some(7),
            next_review_at: Some(explicit_early.clone()),
            ..Default::default()
        })
        .unwrap();

    assert_eq!(proj.next_review_at, Some(explicit_early.clone()));
    assert_eq!(proj.next_review_at(), Some(explicit_early.clone()));
    assert!(!proj.is_due_for_review(utc("2026-12-02T23:59:59.000Z").to_datetime()));
    assert!(proj.is_due_for_review(utc("2026-12-03T08:00:00.000Z").to_datetime()));

    // Postpone via explicit next_review_at override.
    let postponed = storage
        .update_project(
            proj.id,
            UpdateProjectInput {
                last_reviewed_at: Some(Some(utc("2026-12-01T08:00:00.000Z"))),
                next_review_at: Some(Some(explicit_late.clone())),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(postponed.next_review_at, Some(explicit_late.clone()));
    assert_eq!(postponed.next_review_at(), Some(explicit_late.clone()));
    // Even though last_reviewed_at + 7d = 2026-12-08, explicit 2026-12-25 keeps it not due on Dec 10.
    assert!(!postponed.is_due_for_review(utc("2026-12-10T08:00:00.000Z").to_datetime()));

    let due_on_dec10 = storage
        .list_review_projects_at(
            true,
            dt(2026, 12, 10, 10, 0),
            utc("2026-12-10T08:00:00.000Z").to_datetime(),
        )
        .unwrap();
    assert!(due_on_dec10.is_empty());

    // Marking project reviewed automatically clears explicit next_review_at override
    // and resumes periodic last_reviewed_at + review_interval_days progression.
    let reviewed_ts = utc("2026-12-10T09:00:00.000Z");
    let reviewed = storage
        .mark_project_reviewed_at(proj.id, reviewed_ts.clone())
        .unwrap();
    assert_eq!(reviewed.last_reviewed_at, Some(reviewed_ts.clone()));
    assert_eq!(reviewed.next_review_at, None);

    let expected_periodic =
        UtcTimestamp::from_datetime(reviewed_ts.to_datetime() + TimeDelta::days(7)).unwrap();
    assert_eq!(reviewed.next_review_at(), Some(expected_periodic.clone()));

    let reloaded = storage.get_project(proj.id).unwrap().unwrap();
    assert_eq!(reloaded.next_review_at, None);
    assert_eq!(reloaded.next_review_at(), Some(expected_periodic));

    // Closed project returns None even if explicit next_review_at column is populated.
    let closed = storage
        .update_project(
            proj.id,
            UpdateProjectInput {
                status: Some(ProjectStatus::Completed),
                next_review_at: Some(Some(explicit_late)),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(closed.next_review_at(), None);
}

// ===========================================================================
// 4. Tag.children_mutually_exclusive & Task.notification_offsets_json CRUD
// ===========================================================================

#[test]
fn tag_mutually_exclusive_and_task_notification_offsets_crud() {
    let mut storage = Storage::open_in_memory().unwrap();

    let energy = storage
        .create_tag(CreateTagInput {
            title: "精力".into(),
            children_mutually_exclusive: true,
            ..Default::default()
        })
        .unwrap();
    assert!(energy.children_mutually_exclusive);
    assert!(
        storage
            .get_tag(energy.id)
            .unwrap()
            .unwrap()
            .children_mutually_exclusive
    );
    let summaries = storage.list_tags(true).unwrap();
    assert!(
        summaries
            .iter()
            .find(|s| s.tag.id == energy.id)
            .unwrap()
            .tag
            .children_mutually_exclusive
    );

    let offsets_v1 = r#"{"dueBeforeMinutes":[15,60],"onPlanned":true}"#.to_string();
    let offsets_v2 = r#"{"dueBeforeMinutes":[1440],"onDefer":true}"#.to_string();

    let task = storage
        .create_task(CreateTaskInput {
            title: "精细提醒任务".into(),
            notification_offsets_json: Some(offsets_v1.clone()),
            tag_ids: vec![energy.id],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(task.notification_offsets_json, Some(offsets_v1.clone()));

    let detail = storage.get_task_detail(task.id).unwrap().unwrap();
    assert_eq!(detail.task.notification_offsets_json, Some(offsets_v1));
    assert!(detail.tags[0].children_mutually_exclusive);

    // Update both fields and verify persistence.
    let updated_tag = storage
        .update_tag(
            energy.id,
            UpdateTagInput {
                children_mutually_exclusive: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(!updated_tag.children_mutually_exclusive);

    let updated_task = storage
        .update_task(
            task.id,
            UpdateTaskInput {
                notification_offsets_json: Some(Some(offsets_v2.clone())),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(updated_task.notification_offsets_json, Some(offsets_v2));

    let cleared_task = storage
        .update_task(
            task.id,
            UpdateTaskInput {
                notification_offsets_json: Some(None),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(cleared_task.notification_offsets_json, None);
}

// ===========================================================================
// 5. Undo snapshot capture & lossless restoration of all 5 new columns
// ===========================================================================

#[test]
fn undo_snapshots_losslessly_restore_all_five_v3_columns() {
    let mut storage = Storage::open_in_memory().unwrap();
    let proj_planned = local_dt("2026-12-10T09:00");
    let task_planned = local_dt("2026-12-11T10:30");
    let next_review = utc("2026-12-18T08:00:00.000Z");
    let offsets = r#"{"dueBeforeMinutes":[15,60]}"#.to_string();

    let proj = storage
        .create_project(CreateProjectInput {
            title: "Undo项目".into(),
            planned_at: Some(proj_planned.clone()),
            next_review_at: Some(next_review.clone()),
            ..Default::default()
        })
        .unwrap();

    let tag = storage
        .create_tag(CreateTagInput {
            title: "互斥组".into(),
            children_mutually_exclusive: true,
            ..Default::default()
        })
        .unwrap();

    let task = storage
        .create_task(CreateTaskInput {
            title: "Undo任务".into(),
            project_id: Some(proj.id),
            planned_at: Some(task_planned.clone()),
            notification_offsets_json: Some(offsets.clone()),
            tag_ids: vec![tag.id],
            ..Default::default()
        })
        .unwrap();

    // Capture full snapshots before mutation & deletion.
    let proj_snap = storage
        .capture_project_subtree_snapshot(proj.id)
        .unwrap()
        .unwrap();
    let task_snap = storage.capture_task_snapshot(task.id).unwrap().unwrap();
    let tag_snap = storage
        .capture_tag_subtree_snapshot(tag.id)
        .unwrap()
        .unwrap();

    // Mutate all 5 columns, then soft-delete.
    storage
        .update_project(
            proj.id,
            UpdateProjectInput {
                planned_at: Some(None),
                next_review_at: Some(None),
                ..Default::default()
            },
        )
        .unwrap();
    storage
        .update_task(
            task.id,
            UpdateTaskInput {
                planned_at: Some(None),
                notification_offsets_json: Some(None),
                ..Default::default()
            },
        )
        .unwrap();
    storage
        .update_tag(
            tag.id,
            UpdateTagInput {
                children_mutually_exclusive: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
    storage.soft_delete_project(proj.id).unwrap();
    storage.soft_delete_tag(tag.id).unwrap();

    // Restore snapshots and assert all 5 columns round-trip losslessly.
    let restored_tag = storage.restore_tag_subtree_snapshot(&tag_snap).unwrap();
    assert!(restored_tag.children_mutually_exclusive);
    assert!(
        storage
            .get_tag(tag.id)
            .unwrap()
            .unwrap()
            .children_mutually_exclusive
    );

    let restored_proj = storage
        .restore_project_subtree_snapshot(&proj_snap)
        .unwrap();
    assert_eq!(restored_proj.planned_at, Some(proj_planned.clone()));
    assert_eq!(restored_proj.next_review_at, Some(next_review.clone()));

    let reloaded_task = storage.get_task(task.id).unwrap().unwrap();
    assert_eq!(reloaded_task.planned_at, Some(task_planned.clone()));
    assert_eq!(
        reloaded_task.notification_offsets_json,
        Some(offsets.clone())
    );

    // Single-task snapshot restore after edit.
    storage
        .update_task(
            task.id,
            UpdateTaskInput {
                planned_at: Some(Some(local_dt("2026-12-30T15:00"))),
                notification_offsets_json: Some(Some(r#"{"dueBeforeMinutes":[5]}"#.into())),
                ..Default::default()
            },
        )
        .unwrap();
    let restored_task = storage.restore_task_snapshot(&task_snap).unwrap();
    assert_eq!(restored_task.planned_at, Some(task_planned));
    assert_eq!(restored_task.notification_offsets_json, Some(offsets));

    // Editing planned_at on a spawned repeat successor marks it edited so undo preserves it.
    let repeating = storage
        .create_task(CreateTaskInput {
            title: "每日例会".into(),
            due_at: Some(local_dt("2026-12-05T10:00")),
            repeat_rule: Some(RepeatRule {
                anchor: RepeatAnchor::FixedSchedule,
                unit: RepeatUnit::Days,
                interval: 1,
                weekdays: Vec::new(),
                anchor_day: None,
                ..RepeatRule::default()
            }),
            ..Default::default()
        })
        .unwrap();
    let before_snap = storage
        .capture_task_snapshot(repeating.id)
        .unwrap()
        .unwrap();
    let res = storage
        .set_task_status_at(
            repeating.id,
            TaskLifecycleStatus::Completed,
            dt(2026, 12, 5, 9, 0),
        )
        .unwrap();
    let succ_id = res.spawned_next_task.as_ref().unwrap().task.id;
    let after_snap = storage
        .capture_task_snapshot(repeating.id)
        .unwrap()
        .unwrap();
    let spawned_snap = storage.capture_task_snapshot(succ_id).unwrap().unwrap();

    // User sets planned_at on the spawned successor.
    storage
        .update_task(
            succ_id,
            UpdateTaskInput {
                planned_at: Some(Some(local_dt("2026-12-06T09:00"))),
                ..Default::default()
            },
        )
        .unwrap();

    let completion_snap = TaskCompletionUndoSnapshot {
        before_task: before_snap,
        after_task: after_snap,
        spawned_next_task: Some(spawned_snap),
        auto_completed_project_before: None,
        auto_completed_project_after: None,
    };
    let outcome = storage.undo_task_completion(&completion_snap).unwrap();
    assert_eq!(outcome.preserved_edited_successor_id, Some(succ_id));
    assert_eq!(outcome.cleaned_spawned_task_id, None);
}

// ===========================================================================
// 6. Transfer: legacy v0.3.0 (schema_version 2) import & v3 lossless round-trip
// ===========================================================================

#[test]
fn transfer_imports_legacy_v2_json_without_v3_columns_and_round_trips_v3() {
    // 1. Legacy v0.3.0 (schema_version = 2) export JSON missing all 5 v3 fields.
    let legacy_v2_json = r#"{
        "schema_version": 2,
        "exported_at": "2026-12-06T00:30:00.000Z",
        "app_version": "0.3.0",
        "projects": [{
            "id": "00000000-0000-0000-0000-000000000101",
            "title": "旧版 v2 项目",
            "note": null,
            "folder_id": null,
            "sort_key": "a0",
            "project_type": "parallel",
            "status": "active",
            "defer_at": null,
            "due_at": "2026-12-20T23:59",
            "flagged": false,
            "auto_complete": true,
            "review_interval_days": 7,
            "last_reviewed_at": "2026-12-01T08:00:00.000Z",
            "completed_at": null,
            "dropped_at": null,
            "created_at": "2026-12-01T08:00:00.000Z",
            "modified_at": "2026-12-01T08:00:00.000Z",
            "deleted_at": null
        }],
        "tasks": [{
            "id": "00000000-0000-0000-0000-000000000201",
            "title": "旧版 v2 任务",
            "note": null,
            "project_id": "00000000-0000-0000-0000-000000000101",
            "parent_task_id": null,
            "order_mode": "parallel",
            "sort_key": "a0",
            "defer_at": null,
            "due_at": null,
            "flagged": true,
            "estimated_minutes": 15,
            "repeat_rule": null,
            "spawned_next_task_id": null,
            "completed_at": null,
            "dropped_at": null,
            "created_at": "2026-12-01T08:00:00.000Z",
            "modified_at": "2026-12-01T08:00:00.000Z",
            "deleted_at": null
        }],
        "tags": [{
            "id": "00000000-0000-0000-0000-000000000301",
            "title": "旧版 v2 标签",
            "sort_key": "a0",
            "parent_tag_id": null,
            "status": "active",
            "created_at": "2026-12-01T08:00:00.000Z",
            "modified_at": "2026-12-01T08:00:00.000Z",
            "deleted_at": null
        }]
    }"#;

    let mut legacy_target = Storage::open_in_memory().unwrap();
    let report = legacy_target.import_json(legacy_v2_json).unwrap();
    assert_eq!(report.source_schema_version, 2);
    assert_eq!(report.total_inserted(), 3);
    assert_eq!(report.repairs.total(), 0);

    let legacy_proj = legacy_target
        .get_project("00000000-0000-0000-0000-000000000101")
        .unwrap()
        .unwrap();
    assert_eq!(legacy_proj.planned_at, None);
    assert_eq!(legacy_proj.next_review_at, None);

    let legacy_task = legacy_target
        .get_task("00000000-0000-0000-0000-000000000201")
        .unwrap()
        .unwrap();
    assert_eq!(legacy_task.planned_at, None);
    assert_eq!(legacy_task.notification_offsets_json, None);

    let legacy_tag = legacy_target
        .get_tag("00000000-0000-0000-0000-000000000301")
        .unwrap()
        .unwrap();
    assert!(!legacy_tag.children_mutually_exclusive);

    // 2. New v3 export & import round-trip retains all 5 new columns 100% losslessly.
    let mut source = Storage::open_in_memory().unwrap();
    let proj_planned = local_dt("2026-12-12T09:00");
    let next_review = utc("2026-12-22T08:00:00.000Z");
    let task_planned = local_dt("2026-12-13T14:30");
    let offsets =
        r#"{"dueBeforeMinutes":[15,60,1440],"onDefer":true,"onPlanned":true}"#.to_string();

    let proj = source
        .create_project(CreateProjectInput {
            title: "v3 导出项目".into(),
            planned_at: Some(proj_planned.clone()),
            next_review_at: Some(next_review.clone()),
            ..Default::default()
        })
        .unwrap();
    let tag = source
        .create_tag(CreateTagInput {
            title: "优先级".into(),
            children_mutually_exclusive: true,
            ..Default::default()
        })
        .unwrap();
    let task = source
        .create_task(CreateTaskInput {
            title: "v3 导出任务".into(),
            project_id: Some(proj.id),
            planned_at: Some(task_planned.clone()),
            notification_offsets_json: Some(offsets.clone()),
            tag_ids: vec![tag.id],
            ..Default::default()
        })
        .unwrap();

    let exported_json = source.export_json().unwrap();
    let parsed_val: serde_json::Value = serde_json::from_str(&exported_json).unwrap();
    assert_eq!(parsed_val["schema_version"], 3);
    assert_eq!(parsed_val["projects"][0]["planned_at"], "2026-12-12T09:00");
    assert_eq!(
        parsed_val["projects"][0]["next_review_at"],
        "2026-12-22T08:00:00.000Z"
    );
    assert_eq!(parsed_val["tasks"][0]["planned_at"], "2026-12-13T14:30");
    assert_eq!(parsed_val["tasks"][0]["notification_offsets_json"], offsets);
    assert_eq!(parsed_val["tags"][0]["children_mutually_exclusive"], true);

    let mut dest = Storage::open_in_memory().unwrap();
    let import_report = dest.import_json(&exported_json).unwrap();
    assert_eq!(import_report.source_schema_version, 3);
    assert_eq!(import_report.repairs.total(), 0);

    let rt_proj = dest.get_project(proj.id).unwrap().unwrap();
    assert_eq!(rt_proj.planned_at, Some(proj_planned));
    assert_eq!(rt_proj.next_review_at, Some(next_review));

    let rt_task = dest.get_task(task.id).unwrap().unwrap();
    assert_eq!(rt_task.planned_at, Some(task_planned));
    assert_eq!(rt_task.notification_offsets_json, Some(offsets));

    let rt_tag = dest.get_tag(tag.id).unwrap().unwrap();
    assert!(rt_tag.children_mutually_exclusive);
}
