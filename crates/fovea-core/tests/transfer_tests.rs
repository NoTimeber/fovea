//! Integration tests for whole-workspace JSON export (`F-70`) and import-merge (`F-71`).

use std::fs;
use std::path::PathBuf;

use fovea_core::{
    CoreError, CreateFolderInput, CreateProjectInput, CreateTagInput, CreateTaskInput,
    ExportDocument, FolderRecord, OrderMode, ProjectRecord, ProjectStatus, ProjectType,
    RepeatAnchor, RepeatRule, RepeatUnit, SCHEMA_VERSION, SETTING_DUE_SOON_DAYS, SettingRecord,
    Storage, TagRecord, TagStatus, TaskLifecycleStatus, TaskRecord, TaskTagRecord, UpdateTaskInput,
    UtcTimestamp, normalize_defer_at, normalize_due_at,
};
use uuid::Uuid;

const T1: &str = "2026-10-01T08:00:00.000Z";
const T2: &str = "2026-10-02T08:00:00.000Z";
const T3: &str = "2026-10-03T08:00:00.000Z";
/// Clock handed to `import_document_at`; later than every hand-written record timestamp.
const NOW: &str = "2026-11-01T00:00:00.000Z";

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("fovea-transfer-{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).expect("temp dir should be created");
        Self { path }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn ts(raw: &str) -> UtcTimestamp {
    UtcTimestamp::parse(raw).expect("valid test timestamp")
}

fn id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

fn empty_document() -> ExportDocument {
    ExportDocument {
        schema_version: SCHEMA_VERSION,
        exported_at: ts(T3),
        app_version: None,
        folders: Vec::new(),
        projects: Vec::new(),
        tasks: Vec::new(),
        tags: Vec::new(),
        task_tags: Vec::new(),
        perspectives: Vec::new(),
        settings: Vec::new(),
    }
}

fn folder(n: u128, parent: Option<u128>, modified_at: &str) -> FolderRecord {
    FolderRecord {
        id: id(n),
        title: format!("文件夹 {n}"),
        parent_folder_id: parent.map(id),
        sort_key: "a0".to_string(),
        created_at: ts(T1),
        modified_at: ts(modified_at),
        deleted_at: None,
    }
}

fn project(n: u128, folder: Option<u128>, modified_at: &str) -> ProjectRecord {
    ProjectRecord {
        id: id(n),
        title: format!("项目 {n}"),
        note: None,
        folder_id: folder.map(id),
        sort_key: "a0".to_string(),
        project_type: ProjectType::Parallel,
        status: ProjectStatus::Active,
        defer_at: None,
        planned_at: None,
        due_at: None,
        flagged: false,
        auto_complete: false,
        review_interval_days: Some(7),
        last_reviewed_at: Some(ts(T1)),
        next_review_at: None,
        completed_at: None,
        dropped_at: None,
        created_at: ts(T1),
        modified_at: ts(modified_at),
        deleted_at: None,
    }
}

fn task(n: u128, project: Option<u128>, parent: Option<u128>, modified_at: &str) -> TaskRecord {
    TaskRecord {
        id: id(n),
        title: format!("动作 {n}"),
        note: None,
        project_id: project.map(id),
        parent_task_id: parent.map(id),
        order_mode: OrderMode::Parallel,
        sort_key: "a0".to_string(),
        defer_at: None,
        planned_at: None,
        due_at: None,
        flagged: false,
        estimated_minutes: None,
        repeat_rule: None,
        notification_offsets_json: None,
        spawned_next_task_id: None,
        completed_at: None,
        dropped_at: None,
        created_at: ts(T1),
        modified_at: ts(modified_at),
        deleted_at: None,
    }
}

fn tag(n: u128, title: &str, modified_at: &str) -> TagRecord {
    TagRecord {
        id: id(n),
        title: title.to_string(),
        sort_key: "a0".to_string(),
        parent_tag_id: None,
        status: TagStatus::Active,
        children_mutually_exclusive: false,
        created_at: ts(T1),
        modified_at: ts(modified_at),
        deleted_at: None,
    }
}

fn link(n: u128, task: u128, tag: u128, modified_at: &str) -> TaskTagRecord {
    TaskTagRecord {
        id: id(n),
        task_id: id(task),
        tag_id: id(tag),
        sort_key: "a0".to_string(),
        created_at: ts(T1),
        modified_at: ts(modified_at),
        deleted_at: None,
    }
}

fn import(storage: &mut Storage, doc: &ExportDocument) -> fovea_core::ImportReport {
    storage
        .import_document_at(doc, ts(NOW))
        .expect("import should succeed")
}

fn snapshot(storage: &Storage) -> ExportDocument {
    storage.export_document().expect("export should succeed")
}

fn assert_same_tables(left: &ExportDocument, right: &ExportDocument) {
    assert_eq!(left.folders, right.folders, "folders differ");
    assert_eq!(left.projects, right.projects, "projects differ");
    assert_eq!(left.tasks, right.tasks, "tasks differ");
    assert_eq!(left.tags, right.tags, "tags differ");
    assert_eq!(left.task_tags, right.task_tags, "task_tags differ");
    assert_eq!(left.perspectives, right.perspectives, "perspectives differ");
    assert_eq!(left.settings, right.settings, "settings differ");
}

fn assert_foreign_keys_intact(storage: &Storage) {
    let violations: i64 = storage
        .connection()
        .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })
        .expect("foreign_key_check should run");
    assert_eq!(violations, 0, "import left dangling foreign keys");
}

fn find_folder(doc: &ExportDocument, n: u128) -> &FolderRecord {
    doc.folders
        .iter()
        .find(|r| r.id == id(n))
        .expect("folder should be stored")
}

fn find_project(doc: &ExportDocument, n: u128) -> &ProjectRecord {
    doc.projects
        .iter()
        .find(|r| r.id == id(n))
        .expect("project should be stored")
}

fn find_task(doc: &ExportDocument, n: u128) -> &TaskRecord {
    doc.tasks
        .iter()
        .find(|r| r.id == id(n))
        .expect("task should be stored")
}

fn find_tag(doc: &ExportDocument, n: u128) -> &TagRecord {
    doc.tags
        .iter()
        .find(|r| r.id == id(n))
        .expect("tag should be stored")
}

fn find_link(doc: &ExportDocument, n: u128) -> &TaskTagRecord {
    doc.task_tags
        .iter()
        .find(|r| r.id == id(n))
        .expect("task_tag should be stored")
}

/// Builds a workspace through the regular repository API that exercises every table, nested
/// hierarchies, schedule fields, a completed repeating task with its spawned successor, a
/// removed tag link, and cascaded soft deletes.
fn populate_rich_workspace(storage: &mut Storage) {
    let area = storage
        .create_folder(CreateFolderInput {
            title: "工作".to_string(),
            ..Default::default()
        })
        .unwrap();
    let sub_area = storage
        .create_folder(CreateFolderInput {
            title: "客户交付".to_string(),
            parent_folder_id: Some(area.id),
            ..Default::default()
        })
        .unwrap();

    let launch = storage
        .create_project(CreateProjectInput {
            title: "官网改版".to_string(),
            note: Some("第一期只做首页".to_string()),
            folder_id: Some(sub_area.id),
            project_type: ProjectType::Sequential,
            defer_at: Some(normalize_defer_at("2026-12-01").unwrap()),
            due_at: Some(normalize_due_at("2026-12-31").unwrap()),
            flagged: true,
            auto_complete: true,
            review_interval_days: Some(14),
            ..Default::default()
        })
        .unwrap();
    let scrapped = storage
        .create_project(CreateProjectInput {
            title: "已废弃的方案".to_string(),
            ..Default::default()
        })
        .unwrap();

    let office = storage
        .create_tag(CreateTagInput {
            title: "办公室".to_string(),
            ..Default::default()
        })
        .unwrap();
    let phone = storage
        .create_tag(CreateTagInput {
            title: "电话".to_string(),
            parent_tag_id: Some(office.id),
            ..Default::default()
        })
        .unwrap();

    let group = storage
        .create_task(CreateTaskInput {
            title: "准备素材".to_string(),
            project_id: Some(launch.id),
            order_mode: OrderMode::Sequential,
            estimated_minutes: Some(90),
            tag_ids: vec![office.id, phone.id],
            ..Default::default()
        })
        .unwrap();
    storage
        .create_task(CreateTaskInput {
            title: "收集产品截图".to_string(),
            note: Some("分辨率不低于 2x".to_string()),
            project_id: Some(launch.id),
            parent_task_id: Some(group.id),
            flagged: true,
            ..Default::default()
        })
        .unwrap();
    storage.remove_task_tag(group.id, phone.id).unwrap();

    let weekly = storage
        .create_task(CreateTaskInput {
            title: "每周同步进度".to_string(),
            due_at: Some(normalize_due_at("2026-12-07").unwrap()),
            repeat_rule: Some(
                RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Weeks, 1).unwrap(),
            ),
            tag_ids: vec![phone.id],
            ..Default::default()
        })
        .unwrap();
    storage
        .set_task_status(weekly.id, TaskLifecycleStatus::Completed)
        .unwrap();

    let dropped = storage
        .create_task(CreateTaskInput {
            title: "不再需要的调研".to_string(),
            ..Default::default()
        })
        .unwrap();
    storage
        .set_task_status(dropped.id, TaskLifecycleStatus::Dropped)
        .unwrap();

    let trashed = storage
        .create_task(CreateTaskInput {
            title: "误建的动作".to_string(),
            ..Default::default()
        })
        .unwrap();
    storage.soft_delete_task(trashed.id).unwrap();

    storage
        .create_task(CreateTaskInput {
            title: "随项目一起删除".to_string(),
            project_id: Some(scrapped.id),
            tag_ids: vec![office.id],
            ..Default::default()
        })
        .unwrap();
    storage.soft_delete_project(scrapped.id).unwrap();

    storage.set_due_soon_days(5).unwrap();
    storage
        .connection()
        .execute(
            "INSERT INTO perspectives (
                id, title, icon, sort_key, filter_rules_json, group_by, sort_by, sort_order,
                created_at, modified_at
             ) VALUES (?1, '今天可做', 'sun', 'a0', '{\"all\":[]}', 'project', 'due_at', 'desc', ?2, ?2)",
            (Uuid::new_v4().to_string(), T1),
        )
        .unwrap();
}

// ===========================================================================
// 1. Export (F-70)
// ===========================================================================

#[test]
fn export_json_declares_schema_version_and_exported_at_at_top_level() {
    let mut storage = Storage::open_in_memory().unwrap();
    populate_rich_workspace(&mut storage);

    let json = storage.export_json().unwrap();
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();

    assert_eq!(value["schema_version"], SCHEMA_VERSION);
    let exported_at = value["exported_at"]
        .as_str()
        .expect("exported_at is a string");
    UtcTimestamp::parse(exported_at).expect("exported_at is a UTC timestamp");

    for table in [
        "folders",
        "projects",
        "tasks",
        "tags",
        "task_tags",
        "perspectives",
        "settings",
    ] {
        assert!(value[table].is_array(), "'{table}' should be an array");
    }
    assert_eq!(value["folders"].as_array().unwrap().len(), 2);
    assert_eq!(value["projects"].as_array().unwrap().len(), 2);
    assert_eq!(value["perspectives"].as_array().unwrap().len(), 1);

    // Records mirror the SQLite columns in snake_case.
    let subtask = value["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["title"] == "收集产品截图")
        .expect("subtask is exported");
    assert!(subtask["project_id"].is_string());
    assert!(subtask["parent_task_id"].is_string());
    assert_eq!(subtask["flagged"], true);
    assert_eq!(subtask["note"], "分辨率不低于 2x");
    assert!(subtask["deleted_at"].is_null());
}

#[test]
fn export_includes_tombstones_and_repeat_lineage() {
    let mut storage = Storage::open_in_memory().unwrap();
    populate_rich_workspace(&mut storage);

    let doc = snapshot(&storage);

    let trashed = doc.tasks.iter().find(|t| t.title == "误建的动作").unwrap();
    assert!(trashed.deleted_at.is_some());

    let scrapped = doc
        .projects
        .iter()
        .find(|p| p.title == "已废弃的方案")
        .unwrap();
    assert!(scrapped.deleted_at.is_some());

    // The removed tag link survives as a tombstone so a merge cannot resurrect it.
    let removed_links = doc
        .task_tags
        .iter()
        .filter(|l| l.deleted_at.is_some())
        .count();
    assert!(removed_links >= 1);

    // Completing the repeating task spawned a successor that the export links to.
    let occurrences: Vec<&TaskRecord> = doc
        .tasks
        .iter()
        .filter(|t| t.title == "每周同步进度")
        .collect();
    assert_eq!(occurrences.len(), 2);
    let completed = occurrences
        .iter()
        .find(|t| t.completed_at.is_some())
        .unwrap();
    let successor = occurrences
        .iter()
        .find(|t| t.completed_at.is_none())
        .unwrap();
    assert_eq!(completed.spawned_next_task_id, Some(successor.id));
    let rule = completed.repeat_rule.as_deref().expect("rule is exported");
    assert!(RepeatRule::from_json_str(rule).is_ok());

    let due_soon = doc
        .settings
        .iter()
        .find(|s| s.key == SETTING_DUE_SOON_DAYS)
        .unwrap();
    assert_eq!(due_soon.value_json, "5");
}

#[test]
fn export_document_survives_a_json_round_trip() {
    let mut storage = Storage::open_in_memory().unwrap();
    populate_rich_workspace(&mut storage);

    let doc = snapshot(&storage);
    let reparsed = ExportDocument::from_json(&doc.to_json().unwrap()).unwrap();

    assert_eq!(reparsed, doc);
}

// ===========================================================================
// 2. Lossless round trip and idempotence (F-71)
// ===========================================================================

#[test]
fn export_then_import_into_empty_database_is_lossless() {
    let mut source = Storage::open_in_memory().unwrap();
    populate_rich_workspace(&mut source);
    let exported = snapshot(&source);

    let mut target = Storage::open_in_memory().unwrap();
    let report = target.import_json(&exported.to_json().unwrap()).unwrap();

    assert_same_tables(&snapshot(&target), &exported);
    assert_foreign_keys_intact(&target);

    assert_eq!(report.source_schema_version, SCHEMA_VERSION);
    assert_eq!(report.source_exported_at, exported.exported_at);
    assert_eq!(report.folders.inserted, exported.folders.len());
    assert_eq!(report.projects.inserted, exported.projects.len());
    assert_eq!(report.tasks.inserted, exported.tasks.len());
    assert_eq!(report.tags.inserted, exported.tags.len());
    assert_eq!(report.task_tags.inserted, exported.task_tags.len());
    assert_eq!(report.perspectives.inserted, exported.perspectives.len());
    assert_eq!(report.settings.inserted, exported.settings.len());
    assert_eq!(report.total_inserted(), exported.record_count());
    assert_eq!(report.total_updated(), 0);
    assert_eq!(report.repairs.total(), 0);

    // The merged database behaves like the original through the regular query API.
    assert_eq!(target.get_due_soon_days().unwrap(), 5);
    assert_eq!(
        target.list_projects(true).unwrap().len(),
        source.list_projects(true).unwrap().len()
    );
    let source_inbox: Vec<Uuid> = source
        .list_inbox_tasks(true)
        .unwrap()
        .iter()
        .map(|v| v.task.id)
        .collect();
    let target_inbox: Vec<Uuid> = target
        .list_inbox_tasks(true)
        .unwrap()
        .iter()
        .map(|v| v.task.id)
        .collect();
    assert_eq!(target_inbox, source_inbox);
}

#[test]
fn reimporting_an_export_into_its_source_changes_nothing() {
    let mut storage = Storage::open_in_memory().unwrap();
    populate_rich_workspace(&mut storage);
    let exported = snapshot(&storage);

    let report = storage.import_document(&exported).unwrap();

    assert!(report.is_noop());
    assert_eq!(report.total_unchanged(), exported.record_count());
    assert_same_tables(&snapshot(&storage), &exported);
}

#[test]
fn importing_the_same_file_twice_is_idempotent_even_after_repairs() {
    let mut doc = empty_document();
    doc.tasks = vec![task(1, Some(404), None, T1)];
    doc.tags = vec![tag(10, "办公室", T1), tag(11, "办公室", T1)];
    doc.task_tags = vec![link(20, 1, 11, T1)];

    let mut storage = Storage::open_in_memory().unwrap();
    let first = import(&mut storage, &doc);
    assert!(first.repairs.total() > 0);
    let after_first = snapshot(&storage);

    let second = import(&mut storage, &doc);

    assert!(second.is_noop());
    assert_same_tables(&snapshot(&storage), &after_first);
}

// ===========================================================================
// 3. Last-writer-wins merge by id (F-71)
// ===========================================================================

#[test]
fn newer_incoming_record_replaces_local_and_older_one_is_ignored() {
    let mut storage = Storage::open_in_memory().unwrap();
    let mut base = empty_document();
    base.tasks = vec![task(1, None, None, T2)];
    import(&mut storage, &base);

    let mut newer = empty_document();
    let mut renamed = task(1, None, None, T3);
    renamed.title = "较新的标题".to_string();
    renamed.flagged = true;
    newer.tasks = vec![renamed.clone()];
    let report = import(&mut storage, &newer);

    assert_eq!(report.tasks.updated, 1);
    assert_eq!(report.tasks.inserted, 0);
    assert_eq!(find_task(&snapshot(&storage), 1), &renamed);

    let mut older = empty_document();
    let mut stale = task(1, None, None, T1);
    stale.title = "过期的标题".to_string();
    older.tasks = vec![stale];
    let report = import(&mut storage, &older);

    assert_eq!(report.tasks.unchanged, 1);
    assert!(report.is_noop());
    assert_eq!(find_task(&snapshot(&storage), 1), &renamed);
}

#[test]
fn incoming_record_with_equal_modified_at_keeps_the_local_row() {
    let mut storage = Storage::open_in_memory().unwrap();
    let mut base = empty_document();
    base.tasks = vec![task(1, None, None, T2)];
    import(&mut storage, &base);

    let mut conflicting = empty_document();
    let mut same_instant = task(1, None, None, T2);
    same_instant.title = "同一时刻的另一份修改".to_string();
    conflicting.tasks = vec![same_instant];
    let report = import(&mut storage, &conflicting);

    assert!(report.is_noop());
    assert_eq!(find_task(&snapshot(&storage), 1).title, "动作 1");
}

#[test]
fn deletion_propagates_and_a_stale_snapshot_cannot_resurrect_it() {
    let mut device_a = Storage::open_in_memory().unwrap();
    let created = device_a
        .create_task(CreateTaskInput {
            title: "只在旧快照里存活".to_string(),
            ..Default::default()
        })
        .unwrap();
    let stale_snapshot = snapshot(&device_a);

    let mut device_b = Storage::open_in_memory().unwrap();
    device_b.import_document(&stale_snapshot).unwrap();
    assert!(device_b.get_task(created.id).unwrap().is_some());

    device_a.soft_delete_task(created.id).unwrap();
    let report = device_b.import_document(&snapshot(&device_a)).unwrap();

    assert_eq!(report.tasks.updated, 1);
    assert!(device_b.get_task(created.id).unwrap().is_none());
    assert!(device_b.list_inbox_tasks(true).unwrap().is_empty());

    // Importing the pre-deletion snapshot back must not bring the task back on either device.
    assert!(device_a.import_document(&stale_snapshot).unwrap().is_noop());
    assert!(device_b.import_document(&stale_snapshot).unwrap().is_noop());
    assert!(device_a.get_task(created.id).unwrap().is_none());
    assert!(device_b.get_task(created.id).unwrap().is_none());
}

#[test]
fn edits_made_on_two_devices_converge_after_exchanging_exports() {
    let mut device_a = Storage::open_in_memory().unwrap();
    let shared = device_a
        .create_task(CreateTaskInput {
            title: "共同的动作".to_string(),
            ..Default::default()
        })
        .unwrap();
    let mut device_b = Storage::open_in_memory().unwrap();
    device_b.import_document(&snapshot(&device_a)).unwrap();

    device_a
        .create_task(CreateTaskInput {
            title: "只在 A 上新建".to_string(),
            ..Default::default()
        })
        .unwrap();
    device_b
        .update_task(
            shared.id,
            UpdateTaskInput {
                title: Some("在 B 上改名".to_string()),
                ..Default::default()
            },
        )
        .unwrap();

    device_b.import_document(&snapshot(&device_a)).unwrap();
    device_a.import_document(&snapshot(&device_b)).unwrap();

    assert_same_tables(&snapshot(&device_a), &snapshot(&device_b));
    assert_eq!(
        device_a.get_task(shared.id).unwrap().unwrap().title,
        "在 B 上改名"
    );
    assert_eq!(device_a.list_inbox_tasks(false).unwrap().len(), 2);
}

#[test]
fn settings_merge_by_key_with_the_newer_modified_at_winning() {
    let mut storage = Storage::open_in_memory().unwrap();
    storage.set_due_soon_days(5).unwrap();

    let mut stale = empty_document();
    stale.settings = vec![SettingRecord {
        key: SETTING_DUE_SOON_DAYS.to_string(),
        value_json: "3".to_string(),
        modified_at: ts("2000-01-01T00:00:00.000Z"),
    }];
    let report = import(&mut storage, &stale);
    assert_eq!(report.settings.unchanged, 1);
    assert_eq!(storage.get_due_soon_days().unwrap(), 5);

    let mut fresh = empty_document();
    fresh.settings = vec![
        SettingRecord {
            key: SETTING_DUE_SOON_DAYS.to_string(),
            value_json: "9".to_string(),
            modified_at: ts("2999-01-01T00:00:00.000Z"),
        },
        SettingRecord {
            key: "theme".to_string(),
            value_json: "\"dark\"".to_string(),
            modified_at: ts(T1),
        },
    ];
    let report = import(&mut storage, &fresh);
    assert_eq!(report.settings.updated, 1);
    assert_eq!(report.settings.inserted, 1);
    assert_eq!(storage.get_due_soon_days().unwrap(), 9);
}

// ===========================================================================
// 4. Dangling reference repairs (F-71)
// ===========================================================================

#[test]
fn task_whose_project_is_missing_falls_back_to_the_inbox() {
    let mut doc = empty_document();
    doc.tasks = vec![task(1, Some(404), None, T1)];

    let mut storage = Storage::open_in_memory().unwrap();
    let report = import(&mut storage, &doc);

    assert_eq!(report.repairs.tasks_moved_to_inbox, 1);
    assert_eq!(report.repairs.total(), 1);
    let stored = snapshot(&storage);
    let repaired = find_task(&stored, 1);
    assert_eq!(repaired.project_id, None);
    // The repair counts as an edit, so it outranks every older copy of the task.
    assert_eq!(repaired.modified_at, ts(NOW));
    assert_eq!(storage.list_inbox_tasks(false).unwrap().len(), 1);
    assert_foreign_keys_intact(&storage);
}

#[test]
fn task_whose_project_was_deleted_locally_falls_back_to_the_inbox() {
    let mut storage = Storage::open_in_memory().unwrap();
    let doomed = storage
        .create_project(CreateProjectInput {
            title: "本机已删除的项目".to_string(),
            ..Default::default()
        })
        .unwrap();
    storage.soft_delete_project(doomed.id).unwrap();

    // Another device, unaware of the deletion, filed a brand-new task into that project.
    let mut doc = empty_document();
    let mut orphan = task(1, None, None, T1);
    orphan.project_id = Some(doomed.id);
    doc.tasks = vec![orphan];
    let report = import(&mut storage, &doc);

    assert_eq!(report.repairs.tasks_moved_to_inbox, 1);
    assert_eq!(find_task(&snapshot(&storage), 1).project_id, None);
    let inbox = storage.list_inbox_tasks(false).unwrap();
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].task.id, id(1));
}

#[test]
fn subtasks_stay_nested_when_their_whole_project_falls_back_to_the_inbox() {
    let mut doc = empty_document();
    doc.tasks = vec![
        task(1, Some(404), None, T1),
        task(2, Some(404), Some(1), T1),
    ];

    let mut storage = Storage::open_in_memory().unwrap();
    let report = import(&mut storage, &doc);

    assert_eq!(report.repairs.tasks_moved_to_inbox, 2);
    assert_eq!(report.repairs.tasks_promoted_to_top_level, 0);
    let stored = snapshot(&storage);
    assert_eq!(find_task(&stored, 1).project_id, None);
    assert_eq!(find_task(&stored, 2).project_id, None);
    assert_eq!(find_task(&stored, 2).parent_task_id, Some(id(1)));
}

#[test]
fn subtask_with_missing_deleted_or_cross_project_parent_becomes_top_level() {
    let mut doc = empty_document();
    doc.projects = vec![project(100, None, T1), project(101, None, T1)];
    let mut deleted_parent = task(1, Some(100), None, T1);
    deleted_parent.deleted_at = Some(ts(T1));
    doc.tasks = vec![
        deleted_parent,
        task(2, Some(100), Some(1), T1),   // parent is a tombstone
        task(3, Some(100), Some(404), T1), // parent does not exist
        task(4, Some(101), None, T1),
        task(5, Some(100), Some(4), T1), // parent lives in another project
        task(6, Some(101), Some(4), T1), // healthy subtask, must stay nested
    ];

    let mut storage = Storage::open_in_memory().unwrap();
    let report = import(&mut storage, &doc);

    assert_eq!(report.repairs.tasks_promoted_to_top_level, 3);
    assert_eq!(report.repairs.tasks_moved_to_inbox, 0);
    let stored = snapshot(&storage);
    for n in [2, 3, 5] {
        let promoted = find_task(&stored, n);
        assert_eq!(
            promoted.parent_task_id, None,
            "task {n} should be top-level"
        );
        assert_eq!(
            promoted.project_id,
            Some(id(100)),
            "task {n} keeps its project"
        );
        assert_eq!(promoted.modified_at, ts(NOW));
    }
    let healthy = find_task(&stored, 6);
    assert_eq!(healthy.parent_task_id, Some(id(4)));
    assert_eq!(healthy.modified_at, ts(T1));
    assert_foreign_keys_intact(&storage);
}

#[test]
fn project_and_folder_with_missing_or_deleted_parent_move_to_the_root() {
    let mut doc = empty_document();
    let mut deleted_folder = folder(1, None, T1);
    deleted_folder.deleted_at = Some(ts(T1));
    doc.folders = vec![
        deleted_folder,
        folder(2, Some(1), T1),   // parent is a tombstone
        folder(3, Some(404), T1), // parent does not exist
        folder(4, Some(3), T1),   // healthy nesting
    ];
    doc.projects = vec![
        project(10, Some(1), T1),   // folder is a tombstone
        project(11, Some(404), T1), // folder does not exist
        project(12, Some(4), T1),   // healthy
    ];

    let mut storage = Storage::open_in_memory().unwrap();
    let report = import(&mut storage, &doc);

    assert_eq!(report.repairs.folders_promoted_to_root, 2);
    assert_eq!(report.repairs.projects_promoted_to_root, 2);
    let stored = snapshot(&storage);
    assert_eq!(find_folder(&stored, 2).parent_folder_id, None);
    assert_eq!(find_folder(&stored, 3).parent_folder_id, None);
    assert_eq!(find_folder(&stored, 4).parent_folder_id, Some(id(3)));
    assert_eq!(find_project(&stored, 10).folder_id, None);
    assert_eq!(find_project(&stored, 11).folder_id, None);
    assert_eq!(find_project(&stored, 12).folder_id, Some(id(4)));
    assert_eq!(storage.list_active_folders().unwrap().len(), 3);
    assert_foreign_keys_intact(&storage);
}

#[test]
fn tombstones_keep_references_to_rows_that_still_exist() {
    // A project deleted together with its tasks: both tombstones must round-trip untouched.
    let mut doc = empty_document();
    let mut deleted_project = project(100, None, T1);
    deleted_project.deleted_at = Some(ts(T1));
    let mut deleted_task = task(1, Some(100), None, T1);
    deleted_task.deleted_at = Some(ts(T1));
    doc.projects = vec![deleted_project];
    doc.tasks = vec![deleted_task.clone()];

    let mut storage = Storage::open_in_memory().unwrap();
    let report = import(&mut storage, &doc);

    assert_eq!(report.repairs.total(), 0);
    assert_eq!(find_task(&snapshot(&storage), 1), &deleted_task);
}

#[test]
fn task_tag_links_to_deleted_rows_are_soft_deleted_and_orphans_are_discarded() {
    let mut doc = empty_document();
    let mut deleted_tag = tag(10, "已删除的标签", T1);
    deleted_tag.deleted_at = Some(ts(T1));
    let mut deleted_task = task(2, None, None, T1);
    deleted_task.deleted_at = Some(ts(T1));
    doc.tasks = vec![task(1, None, None, T1), deleted_task];
    doc.tags = vec![deleted_tag, tag(11, "办公室", T1)];
    doc.task_tags = vec![
        link(20, 1, 10, T1),   // tag is a tombstone
        link(21, 2, 11, T1),   // task is a tombstone
        link(22, 404, 11, T1), // task does not exist anywhere
        link(23, 1, 404, T1),  // tag does not exist anywhere
        link(24, 1, 11, T1),   // healthy
    ];

    let mut storage = Storage::open_in_memory().unwrap();
    let report = import(&mut storage, &doc);

    assert_eq!(report.repairs.task_tags_soft_deleted, 2);
    assert_eq!(report.repairs.task_tags_discarded, 2);
    assert_eq!(report.task_tags.inserted, 3);
    let stored = snapshot(&storage);
    assert_eq!(stored.task_tags.len(), 3);
    for n in [20, 21] {
        let removed = find_link(&stored, n);
        assert_eq!(removed.deleted_at, Some(ts(NOW)));
        assert_eq!(removed.modified_at, ts(NOW));
    }
    assert_eq!(find_link(&stored, 24).deleted_at, None);
    let tagged = storage.list_tag_tasks(id(11), false).unwrap();
    assert_eq!(tagged.len(), 1);
    assert_eq!(tagged[0].task.id, id(1));
    assert_foreign_keys_intact(&storage);
}

#[test]
fn redundant_active_links_for_the_same_task_and_tag_collapse_to_the_oldest() {
    let mut doc = empty_document();
    doc.tasks = vec![task(1, None, None, T1)];
    doc.tags = vec![tag(10, "办公室", T1)];
    let mut younger = link(21, 1, 10, T1);
    younger.created_at = ts(T2);
    younger.modified_at = ts(T2);
    doc.task_tags = vec![link(20, 1, 10, T1), younger];

    let mut storage = Storage::open_in_memory().unwrap();
    let report = import(&mut storage, &doc);

    assert_eq!(report.repairs.task_tags_deduplicated, 1);
    let stored = snapshot(&storage);
    assert_eq!(find_link(&stored, 20).deleted_at, None);
    assert_eq!(find_link(&stored, 21).deleted_at, Some(ts(NOW)));
    assert_eq!(storage.list_tag_tasks(id(10), false).unwrap().len(), 1);
}

// ===========================================================================
// 5. Merge conflicts that would otherwise break storage invariants
// ===========================================================================

#[test]
fn incoming_tag_with_a_duplicate_title_folds_the_younger_local_tag_into_it() {
    let mut storage = Storage::open_in_memory().unwrap();
    let local_tag = storage
        .create_tag(CreateTagInput {
            title: "办公室".to_string(),
            ..Default::default()
        })
        .unwrap();
    let local_child = storage
        .create_tag(CreateTagInput {
            title: "工位".to_string(),
            parent_tag_id: Some(local_tag.id),
            ..Default::default()
        })
        .unwrap();
    let local_task = storage
        .create_task(CreateTaskInput {
            title: "本机的动作".to_string(),
            tag_ids: vec![local_tag.id],
            ..Default::default()
        })
        .unwrap();

    // The other device created its own "办公室" tag years earlier, so that one survives.
    let mut doc = empty_document();
    let mut incoming_tag = tag(10, "办公室", T1);
    incoming_tag.created_at = ts("2020-01-01T00:00:00.000Z");
    doc.tags = vec![incoming_tag];
    doc.tasks = vec![task(1, None, None, T1)];
    doc.task_tags = vec![link(20, 1, 10, T1)];
    let report = import(&mut storage, &doc);

    assert_eq!(report.repairs.tags_merged_by_title, 1);
    assert!(storage.get_tag(local_tag.id).unwrap().is_none());
    let survivors: Vec<Uuid> = storage
        .list_tags(true)
        .unwrap()
        .iter()
        .filter(|summary| summary.tag.title == "办公室")
        .map(|summary| summary.tag.id)
        .collect();
    assert_eq!(survivors, vec![id(10)]);

    // Both devices' tasks now carry the surviving tag, and the child tag followed its parent.
    let mut tagged: Vec<Uuid> = storage
        .list_tag_tasks(id(10), false)
        .unwrap()
        .iter()
        .map(|view| view.task.id)
        .collect();
    tagged.sort();
    let mut expected = vec![id(1), local_task.id];
    expected.sort();
    assert_eq!(tagged, expected);
    assert_eq!(
        storage
            .get_tag(local_child.id)
            .unwrap()
            .unwrap()
            .parent_tag_id,
        Some(id(10))
    );
    assert_foreign_keys_intact(&storage);
}

#[test]
fn incoming_tag_with_a_duplicate_title_is_folded_into_the_older_local_tag() {
    let mut storage = Storage::open_in_memory().unwrap();
    let local_tag = storage
        .create_tag(CreateTagInput {
            title: "办公室".to_string(),
            ..Default::default()
        })
        .unwrap();

    let mut doc = empty_document();
    let mut incoming_tag = tag(10, "办公室", "2999-01-01T00:00:00.000Z");
    incoming_tag.created_at = ts("2999-01-01T00:00:00.000Z");
    doc.tags = vec![incoming_tag];
    doc.tasks = vec![task(1, None, None, T1)];
    doc.task_tags = vec![link(20, 1, 10, T1)];
    let report = import(&mut storage, &doc);

    assert_eq!(report.repairs.tags_merged_by_title, 1);
    assert!(storage.get_tag(local_tag.id).unwrap().is_some());
    let stored = snapshot(&storage);
    assert!(find_tag(&stored, 10).deleted_at.is_some());
    assert_eq!(find_link(&stored, 20).tag_id, local_tag.id);
    let tagged = storage.list_tag_tasks(local_tag.id, false).unwrap();
    assert_eq!(tagged.len(), 1);
    assert_eq!(tagged[0].task.id, id(1));
}

#[test]
fn tags_can_swap_titles_in_a_single_import() {
    let mut storage = Storage::open_in_memory().unwrap();
    let mut base = empty_document();
    base.tags = vec![tag(10, "甲", T1), tag(11, "乙", T1)];
    import(&mut storage, &base);

    let mut swapped = empty_document();
    swapped.tags = vec![tag(10, "乙", T2), tag(11, "甲", T2)];
    let report = import(&mut storage, &swapped);

    assert_eq!(report.tags.updated, 2);
    assert_eq!(report.repairs.total(), 0);
    let stored = snapshot(&storage);
    assert_eq!(find_tag(&stored, 10).title, "乙");
    assert_eq!(find_tag(&stored, 11).title, "甲");
    assert_eq!(find_tag(&stored, 10).deleted_at, None);
    assert_eq!(find_tag(&stored, 11).deleted_at, None);
}

#[test]
fn conflicting_folder_moves_never_leave_a_cycle() {
    let mut storage = Storage::open_in_memory().unwrap();
    let mut base = empty_document();
    base.folders = vec![folder(1, None, T1), folder(2, Some(1), T1)];
    import(&mut storage, &base);

    // Meanwhile another device moved folder 1 underneath folder 2.
    let mut conflicting = empty_document();
    conflicting.folders = vec![folder(1, Some(2), T2)];
    let report = import(&mut storage, &conflicting);

    assert_eq!(report.repairs.hierarchy_cycles_broken, 1);
    let stored = snapshot(&storage);
    // The more recent move is the one undone, restoring a tree rooted at folder 1.
    assert_eq!(find_folder(&stored, 1).parent_folder_id, None);
    assert_eq!(find_folder(&stored, 1).modified_at, ts(NOW));
    assert_eq!(find_folder(&stored, 2).parent_folder_id, Some(id(1)));
    assert_eq!(storage.list_active_folders().unwrap().len(), 2);
}

#[test]
fn conflicting_subtask_moves_never_leave_a_cycle() {
    let mut storage = Storage::open_in_memory().unwrap();
    let mut base = empty_document();
    base.tasks = vec![task(1, None, None, T1), task(2, None, Some(1), T1)];
    import(&mut storage, &base);

    let mut conflicting = empty_document();
    conflicting.tasks = vec![task(1, None, Some(2), T2)];
    let report = import(&mut storage, &conflicting);

    assert_eq!(report.repairs.hierarchy_cycles_broken, 1);
    let stored = snapshot(&storage);
    assert_eq!(find_task(&stored, 1).parent_task_id, None);
    assert_eq!(find_task(&stored, 2).parent_task_id, Some(id(1)));
    assert_eq!(storage.list_inbox_tasks(false).unwrap().len(), 2);
}

// ===========================================================================
// 6. Rejected files leave the database untouched
// ===========================================================================

fn assert_rejected_without_changes(doc: &ExportDocument, expected_fragment: &str) {
    let mut storage = Storage::open_in_memory().unwrap();
    populate_rich_workspace(&mut storage);
    let before = snapshot(&storage);

    let err = storage
        .import_document_at(doc, ts(NOW))
        .expect_err("import should be rejected");

    match &err {
        CoreError::Validation(message) => assert!(
            message.contains(expected_fragment),
            "unexpected validation message: {message}"
        ),
        other => panic!("expected a validation error, got {other:?}"),
    }
    assert_same_tables(&snapshot(&storage), &before);
}

#[test]
fn import_rejects_a_file_from_a_newer_schema_version() {
    let mut doc = empty_document();
    doc.schema_version = SCHEMA_VERSION + 1;
    doc.tasks = vec![task(1, None, None, T1)];

    assert_rejected_without_changes(&doc, "newer than supported");
}

#[test]
fn import_rejects_schema_version_zero() {
    let mut doc = empty_document();
    doc.schema_version = 0;

    assert_rejected_without_changes(&doc, "schema_version 0");
}

#[test]
fn import_rejects_duplicate_ids_within_one_table() {
    let mut doc = empty_document();
    doc.tasks = vec![task(1, None, None, T1), task(1, None, None, T2)];

    assert_rejected_without_changes(&doc, "appears more than once");
}

#[test]
fn import_rejects_records_that_violate_table_constraints() {
    let mut blank_title = empty_document();
    let mut untitled = task(1, None, None, T1);
    untitled.title = "   ".to_string();
    // A valid record ahead of the bad one must not be written either.
    blank_title.tasks = vec![task(2, None, None, T1), untitled];
    assert_rejected_without_changes(&blank_title, "empty title");

    let mut self_parent = empty_document();
    self_parent.folders = vec![folder(1, Some(1), T1)];
    assert_rejected_without_changes(&self_parent, "its own parent");

    let mut both_states = empty_document();
    let mut contradictory = task(1, None, None, T1);
    contradictory.completed_at = Some(ts(T1));
    contradictory.dropped_at = Some(ts(T1));
    both_states.tasks = vec![contradictory];
    assert_rejected_without_changes(&both_states, "both completed and dropped");

    let mut zero_interval = empty_document();
    let mut never_reviewed = project(100, None, T1);
    never_reviewed.review_interval_days = Some(0);
    zero_interval.projects = vec![never_reviewed];
    assert_rejected_without_changes(&zero_interval, "review_interval_days");
}

#[test]
fn import_rejects_text_that_is_not_an_export_file() {
    let mut storage = Storage::open_in_memory().unwrap();
    populate_rich_workspace(&mut storage);
    let before = snapshot(&storage);

    for malformed in [
        "not json at all",
        "{}",
        r#"{"schema_version": 2}"#,
        r#"{"schema_version": 2, "exported_at": "yesterday"}"#,
        r#"{"schema_version": 2, "exported_at": "2026-10-01T08:00:00.000Z", "tasks": [{"id": "nope"}]}"#,
    ] {
        let err = storage
            .import_json(malformed)
            .expect_err("malformed input should be rejected");
        assert!(
            matches!(err, CoreError::Serialization(_)),
            "expected a serialization error for {malformed:?}, got {err:?}"
        );
    }
    assert_same_tables(&snapshot(&storage), &before);
}

#[test]
fn import_accepts_schema_version_1_files_that_predate_the_v2_columns() {
    let legacy = r#"{
        "schema_version": 1,
        "exported_at": "2026-10-01T08:00:00.000Z",
        "projects": [{
            "id": "00000000-0000-0000-0000-000000000064",
            "title": "旧版项目",
            "note": null,
            "folder_id": null,
            "sort_key": "a0",
            "project_type": "single_actions",
            "status": "on_hold",
            "defer_at": null,
            "due_at": "2026-12-31T23:59",
            "flagged": true,
            "review_interval_days": null,
            "last_reviewed_at": null,
            "completed_at": null,
            "dropped_at": null,
            "created_at": "2026-10-01T08:00:00.000Z",
            "modified_at": "2026-10-01T08:00:00.000Z",
            "deleted_at": null
        }],
        "tasks": [{
            "id": "00000000-0000-0000-0000-000000000001",
            "title": "旧版动作",
            "project_id": "00000000-0000-0000-0000-000000000064",
            "order_mode": "sequential",
            "sort_key": "a0",
            "flagged": false,
            "estimated_minutes": 25,
            "created_at": "2026-10-01T08:00:00.000Z",
            "modified_at": "2026-10-01T08:00:00.000Z"
        }]
    }"#;

    let mut storage = Storage::open_in_memory().unwrap();
    let report = storage.import_json(legacy).unwrap();

    assert_eq!(report.source_schema_version, 1);
    assert_eq!(report.total_inserted(), 2);
    assert_eq!(report.repairs.total(), 0);
    let stored = snapshot(&storage);
    let project = find_project(&stored, 100);
    assert!(!project.auto_complete);
    assert_eq!(project.project_type, ProjectType::SingleActions);
    assert_eq!(project.status, ProjectStatus::OnHold);
    let task = find_task(&stored, 1);
    assert_eq!(task.spawned_next_task_id, None);
    assert_eq!(task.estimated_minutes, Some(25));
    assert_eq!(task.project_id, Some(id(100)));
}

// ===========================================================================
// 7. File-based export and import
// ===========================================================================

#[test]
fn export_to_file_and_import_from_file_round_trip_between_databases() {
    let dir = TempDirGuard::new("file-round-trip");
    let export_path = dir.path.join("nested").join("exports").join("fovea.json");

    let mut source = Storage::open(dir.path.join("source.db")).unwrap();
    populate_rich_workspace(&mut source);
    let summary = source.export_json_to_file(&export_path).unwrap();

    assert_eq!(summary.path, export_path);
    assert_eq!(summary.schema_version, SCHEMA_VERSION);
    assert_eq!(summary.record_count, snapshot(&source).record_count());
    assert_eq!(
        summary.bytes_written,
        fs::metadata(&export_path).unwrap().len()
    );
    let leftovers: Vec<String> = fs::read_dir(export_path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name != "fovea.json")
        .collect();
    assert!(
        leftovers.is_empty(),
        "temporary files left behind: {leftovers:?}"
    );

    let mut target = Storage::open(dir.path.join("target.db")).unwrap();
    let report = target.import_json_from_file(&export_path).unwrap();

    assert_eq!(report.total_inserted(), summary.record_count);
    assert_same_tables(&snapshot(&target), &snapshot(&source));
    assert_foreign_keys_intact(&target);
}

#[test]
fn export_to_file_replaces_an_existing_export_atomically() {
    let dir = TempDirGuard::new("file-overwrite");
    let export_path = dir.path.join("fovea.json");
    fs::write(&export_path, "stale contents").unwrap();

    let mut storage = Storage::open_in_memory().unwrap();
    populate_rich_workspace(&mut storage);
    storage.export_json_to_file(&export_path).unwrap();

    let written = fs::read_to_string(&export_path).unwrap();
    let reparsed = ExportDocument::from_json(&written).unwrap();
    assert_same_tables(&reparsed, &snapshot(&storage));
}

#[test]
fn file_based_transfer_reports_io_and_path_errors() {
    let dir = TempDirGuard::new("file-errors");
    let mut storage = Storage::open_in_memory().unwrap();

    let missing = storage.import_json_from_file(dir.path.join("does-not-exist.json"));
    assert!(matches!(missing, Err(CoreError::Io(_))));

    let no_file_name = storage.export_json_to_file("");
    assert!(matches!(no_file_name, Err(CoreError::Validation(_))));
}
