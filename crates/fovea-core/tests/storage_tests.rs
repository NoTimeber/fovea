use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use fovea_core::{
    CoreError, SCHEMA_VERSION, Storage, UtcTimestamp, WorkspaceCounts, normalize_defer_at,
    normalize_due_at,
};
use uuid::Uuid;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("fovea-{prefix}-{}", Uuid::new_v4()));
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

fn list_user_tables(storage: &Storage) -> BTreeSet<String> {
    let mut stmt = storage
        .connection()
        .prepare(
            "SELECT name FROM sqlite_master
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        )
        .expect("query sqlite_master");
    stmt.query_map([], |row| row.get::<_, String>(0))
        .expect("map table names")
        .map(|res| res.expect("table name string"))
        .collect()
}

fn list_table_columns(storage: &Storage, table: &str) -> BTreeSet<String> {
    let sql = format!("PRAGMA table_info({table})");
    let mut stmt = storage
        .connection()
        .prepare(&sql)
        .expect("pragma table_info");
    stmt.query_map([], |row| row.get::<_, String>(1))
        .expect("map column names")
        .map(|res| res.expect("column name"))
        .collect()
}

#[test]
fn migrations_create_seven_tables_enable_wal_and_are_idempotent() {
    let dir = TempDirGuard::new("wal-migrate");
    let db_path = dir.path().join("nested").join("data").join("fovea.db");

    {
        let storage = Storage::open(&db_path).expect("open file storage");
        assert_eq!(storage.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(storage.journal_mode().unwrap().to_lowercase(), "wal");
        assert!(storage.foreign_keys_enabled().unwrap());

        let expected_tables: BTreeSet<String> = [
            "folders",
            "projects",
            "tasks",
            "tags",
            "task_tags",
            "perspectives",
            "settings",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(list_user_tables(&storage), expected_tables);

        // Verify key schema columns required by the specification.
        let task_cols = list_table_columns(&storage, "tasks");
        assert!(task_cols.contains("order_mode"));
        assert!(task_cols.contains("defer_at"));
        assert!(task_cols.contains("due_at"));
        assert!(task_cols.contains("repeat_rule"));
        assert!(task_cols.contains("estimated_minutes"));

        let task_tag_cols = list_table_columns(&storage, "task_tags");
        for required in [
            "id",
            "task_id",
            "tag_id",
            "sort_key",
            "created_at",
            "modified_at",
            "deleted_at",
        ] {
            assert!(
                task_tag_cols.contains(required),
                "task_tags missing required column '{required}'"
            );
        }

        // Insert a setting row so we can confirm reopening preserves data idempotently.
        let now = UtcTimestamp::now();
        storage
            .connection()
            .execute(
                "INSERT INTO settings (key, value_json, modified_at) VALUES (?1, ?2, ?3)",
                ("due_soon_days", "2", now.as_str()),
            )
            .expect("insert setting");
    }

    // Reopen the same file DB and verify idempotent migration and persistence.
    let reopened = Storage::open(&db_path).expect("reopen file storage");
    assert_eq!(reopened.schema_version().unwrap(), SCHEMA_VERSION);
    assert_eq!(reopened.journal_mode().unwrap().to_lowercase(), "wal");
    let value: String = reopened
        .connection()
        .query_row(
            "SELECT value_json FROM settings WHERE key = 'due_soon_days'",
            [],
            |row| row.get(0),
        )
        .expect("setting persisted across reopen");
    assert_eq!(value, "2");
}

#[test]
fn newer_database_schema_version_is_rejected() {
    let dir = TempDirGuard::new("future-schema");
    let db_path = dir.path().join("future.db");

    {
        let storage = Storage::open(&db_path).expect("create db");
        storage
            .connection()
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .expect("bump user_version");
    }

    let err = match Storage::open(&db_path) {
        Ok(_) => panic!("opening a newer schema version should fail"),
        Err(err) => err,
    };
    assert!(matches!(err, CoreError::Storage(_)));
}

#[test]
fn soft_deleted_tag_allows_recreating_active_tag_with_same_title() {
    let storage = Storage::open_in_memory().expect("in-memory storage");
    let conn = storage.connection();

    let t1 = UtcTimestamp::parse("2026-12-03T06:00:00.000Z").unwrap();
    let tag1_id = Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO tags (id, title, sort_key, created_at, modified_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        (&tag1_id, "办公室", "a0", t1.as_str(), t1.as_str()),
    )
    .expect("insert first active tag");

    // Inserting another active tag with the exact same title must fail.
    let dup_id = Uuid::new_v4().to_string();
    let dup_result = conn.execute(
        "INSERT INTO tags (id, title, sort_key, created_at, modified_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        (&dup_id, "办公室", "a1", t1.as_str(), t1.as_str()),
    );
    assert!(
        dup_result.is_err(),
        "duplicate active tag title should violate partial unique index"
    );

    // Soft-delete the first tag by setting deleted_at AND advancing modified_at.
    let t2 = t1.advance_monotonically();
    assert!(t2 > t1);
    conn.execute(
        "UPDATE tags SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
        (t2.as_str(), &tag1_id),
    )
    .expect("soft-delete first tag");

    // Recreating an active tag with the same title must now succeed.
    let tag2_id = Uuid::new_v4().to_string();
    let t3 = t2.advance_monotonically();
    conn.execute(
        "INSERT INTO tags (id, title, sort_key, created_at, modified_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        (&tag2_id, "办公室", "a2", t3.as_str(), t3.as_str()),
    )
    .expect("recreate active tag with same title after soft delete");

    // Confirm both rows exist: one tombstone with updated modified_at, one active.
    let (total_rows, active_rows): (i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), COUNT(CASE WHEN deleted_at IS NULL THEN 1 END)
             FROM tags WHERE title = '办公室'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("count tag rows");
    assert_eq!(total_rows, 2);
    assert_eq!(active_rows, 1);

    let (stored_deleted, stored_modified): (Option<String>, String) = conn
        .query_row(
            "SELECT deleted_at, modified_at FROM tags WHERE id = ?1",
            [&tag1_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read tombstone row");
    assert_eq!(stored_deleted.as_deref(), Some(t2.as_str()));
    assert_eq!(stored_modified, t2.as_str());
    assert!(stored_modified.as_str() > t1.as_str());
}

#[test]
fn task_tags_soft_delete_enforces_active_uniqueness_and_allows_reattach() {
    let storage = Storage::open_in_memory().expect("in-memory storage");
    let conn = storage.connection();

    let t1 = UtcTimestamp::parse("2026-12-03T06:00:00.000Z").unwrap();
    let task_id = Uuid::new_v4().to_string();
    let tag_id = Uuid::new_v4().to_string();
    let link1_id = Uuid::new_v4().to_string();

    conn.execute(
        "INSERT INTO tasks (id, title, sort_key, created_at, modified_at)
         VALUES (?1, '准备周会材料', 'a0', ?2, ?2)",
        (&task_id, t1.as_str()),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO tags (id, title, sort_key, created_at, modified_at)
         VALUES (?1, '重要', 'a0', ?2, ?2)",
        (&tag_id, t1.as_str()),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO task_tags (id, task_id, tag_id, sort_key, created_at, modified_at)
         VALUES (?1, ?2, ?3, 'a0', ?4, ?4)",
        (&link1_id, &task_id, &tag_id, t1.as_str()),
    )
    .unwrap();

    // Duplicate active attachment must fail.
    let dup = conn.execute(
        "INSERT INTO task_tags (id, task_id, tag_id, sort_key, created_at, modified_at)
         VALUES (?1, ?2, ?3, 'a1', ?4, ?4)",
        (Uuid::new_v4().to_string(), &task_id, &tag_id, t1.as_str()),
    );
    assert!(dup.is_err());

    // Soft-delete the attachment (tombstone keeps id + updated modified_at).
    let t2 = t1.advance_monotonically();
    conn.execute(
        "UPDATE task_tags SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
        (t2.as_str(), &link1_id),
    )
    .unwrap();

    // Re-attaching the same tag with a new UUID succeeds while preserving tombstone history.
    let link2_id = Uuid::new_v4().to_string();
    let t3 = t2.advance_monotonically();
    conn.execute(
        "INSERT INTO task_tags (id, task_id, tag_id, sort_key, created_at, modified_at)
         VALUES (?1, ?2, ?3, 'a2', ?4, ?4)",
        (&link2_id, &task_id, &tag_id, t3.as_str()),
    )
    .unwrap();

    let (total, active): (i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), COUNT(CASE WHEN deleted_at IS NULL THEN 1 END)
             FROM task_tags WHERE task_id = ?1 AND tag_id = ?2",
            (&task_id, &tag_id),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(total, 2);
    assert_eq!(active, 1);
}

#[test]
fn task_constraints_enforce_mutually_exclusive_completed_and_dropped() {
    let storage = Storage::open_in_memory().expect("in-memory storage");
    let now = UtcTimestamp::now();
    let res = storage.connection().execute(
        "INSERT INTO tasks (id, title, sort_key, completed_at, dropped_at, created_at, modified_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        (
            Uuid::new_v4().to_string(),
            "无效双终态任务",
            "a0",
            now.as_str(),
            now.as_str(),
            now.as_str(),
            now.as_str(),
        ),
    );
    assert!(
        res.is_err(),
        "completed_at and dropped_at must be mutually exclusive"
    );
}

#[test]
fn workspace_counts_accurate_across_empty_populated_and_soft_deleted_states() {
    let storage = Storage::open_in_memory().expect("in-memory storage");

    // 1. Empty database counts.
    assert_eq!(
        storage.get_workspace_counts().unwrap(),
        WorkspaceCounts {
            inbox_tasks: 0,
            active_projects: 0,
            active_tags: 0,
            flagged_tasks: 0,
            forecast_due_tasks: 0,
            due_review_projects: 0,
            schema_version: SCHEMA_VERSION,
        }
    );

    let conn = storage.connection();
    let t1 = UtcTimestamp::parse("2026-12-03T07:00:00.000Z").unwrap();

    // Insert projects: 1 active unflagged, 1 active flagged, 1 on_hold.
    let proj_normal = Uuid::new_v4().to_string();
    let proj_flagged = Uuid::new_v4().to_string();
    let proj_on_hold = Uuid::new_v4().to_string();

    conn.execute(
        "INSERT INTO projects (id, title, sort_key, project_type, status, flagged, created_at, modified_at)
         VALUES (?1, '常规项目', 'a0', 'parallel', 'active', 0, ?2, ?2)",
        (&proj_normal, t1.as_str()),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projects (id, title, sort_key, project_type, status, flagged, created_at, modified_at)
         VALUES (?1, '重点项目', 'a1', 'sequential', 'active', 1, ?2, ?2)",
        (&proj_flagged, t1.as_str()),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projects (id, title, sort_key, project_type, status, flagged, created_at, modified_at)
         VALUES (?1, '搁置项目', 'a2', 'single_actions', 'on_hold', 0, ?2, ?2)",
        (&proj_on_hold, t1.as_str()),
    )
    .unwrap();

    // Insert inbox tasks: 2 active (1 flagged, 1 unflagged), 1 completed, 1 dropped.
    let inbox_unflagged = Uuid::new_v4().to_string();
    let inbox_flagged = Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO tasks (id, title, sort_key, flagged, created_at, modified_at)
         VALUES (?1, '收件箱普通任务', 'a0', 0, ?2, ?2)",
        (&inbox_unflagged, t1.as_str()),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO tasks (id, title, sort_key, flagged, created_at, modified_at)
         VALUES (?1, '收件箱旗标任务', 'a1', 1, ?2, ?2)",
        (&inbox_flagged, t1.as_str()),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO tasks (id, title, sort_key, flagged, completed_at, created_at, modified_at)
         VALUES (?1, '已完成收件箱任务', 'a2', 1, ?2, ?2, ?2)",
        (Uuid::new_v4().to_string(), t1.as_str()),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO tasks (id, title, sort_key, flagged, dropped_at, created_at, modified_at)
         VALUES (?1, '已放弃收件箱任务', 'a3', 1, ?2, ?2, ?2)",
        (Uuid::new_v4().to_string(), t1.as_str()),
    )
    .unwrap();

    // Insert project tasks: 1 in normal project, 1 unflagged in flagged project (inherits flag!).
    conn.execute(
        "INSERT INTO tasks (id, title, project_id, sort_key, flagged, created_at, modified_at)
         VALUES (?1, '常规项目任务', ?2, 'a0', 0, ?3, ?3)",
        (Uuid::new_v4().to_string(), &proj_normal, t1.as_str()),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO tasks (id, title, project_id, sort_key, flagged, created_at, modified_at)
         VALUES (?1, '继承旗标任务', ?2, 'a0', 0, ?3, ?3)",
        (Uuid::new_v4().to_string(), &proj_flagged, t1.as_str()),
    )
    .unwrap();

    // Insert tags: 2 active, 1 on_hold.
    let tag_active_1 = Uuid::new_v4().to_string();
    let tag_active_2 = Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO tags (id, title, sort_key, status, created_at, modified_at)
         VALUES (?1, '电脑', 'a0', 'active', ?2, ?2)",
        (&tag_active_1, t1.as_str()),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO tags (id, title, sort_key, status, created_at, modified_at)
         VALUES (?1, '外出', 'a1', 'active', ?2, ?2)",
        (&tag_active_2, t1.as_str()),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO tags (id, title, sort_key, status, created_at, modified_at)
         VALUES (?1, '等待', 'a2', 'on_hold', ?2, ?2)",
        (Uuid::new_v4().to_string(), t1.as_str()),
    )
    .unwrap();

    // 2. Populated counts:
    // inbox_tasks: 2, active_projects: 2, active_tags: 2, flagged_tasks: 2 (1 direct + 1 inherited).
    assert_eq!(
        storage.get_workspace_counts().unwrap(),
        WorkspaceCounts {
            inbox_tasks: 2,
            active_projects: 2,
            active_tags: 2,
            flagged_tasks: 2,
            forecast_due_tasks: 0,
            due_review_projects: 0,
            schema_version: SCHEMA_VERSION,
        }
    );

    // 3. Soft-delete 1 unflagged inbox task, the flagged project, and 1 active tag.
    let t2 = t1.advance_monotonically();
    conn.execute(
        "UPDATE tasks SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
        (t2.as_str(), &inbox_unflagged),
    )
    .unwrap();
    conn.execute(
        "UPDATE projects SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
        (t2.as_str(), &proj_flagged),
    )
    .unwrap();
    conn.execute(
        "UPDATE tags SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
        (t2.as_str(), &tag_active_1),
    )
    .unwrap();

    // Soft-deleting proj_flagged also stops its child task from inheriting a flag!
    assert_eq!(
        storage.get_workspace_counts().unwrap(),
        WorkspaceCounts {
            inbox_tasks: 1,
            active_projects: 1,
            active_tags: 1,
            flagged_tasks: 1,
            forecast_due_tasks: 0,
            due_review_projects: 0,
            schema_version: SCHEMA_VERSION,
        }
    );
}

#[test]
fn online_backup_from_wal_database_is_self_contained_and_complete() {
    let dir = TempDirGuard::new("wal-backup");
    let source_path = dir.path().join("live").join("fovea.db");
    let backup_path = dir.path().join("backups").join("fovea-snapshot.db");

    let now = UtcTimestamp::parse("2026-12-03T07:15:00.000Z").unwrap();
    let defer_at = normalize_defer_at("2026-12-04").unwrap();
    let due_at = normalize_due_at("2026-12-05T23:59").unwrap();

    let folder_id = Uuid::new_v4().to_string();
    let project_id = Uuid::new_v4().to_string();
    let task_id = Uuid::new_v4().to_string();
    let tag_id = Uuid::new_v4().to_string();
    let task_tag_id = Uuid::new_v4().to_string();

    {
        let storage = Storage::open(&source_path).expect("open WAL source db");
        assert_eq!(storage.journal_mode().unwrap().to_lowercase(), "wal");

        let conn = storage.connection();
        conn.execute(
            "INSERT INTO folders (id, title, sort_key, created_at, modified_at)
             VALUES (?1, '工作', 'a0', ?2, ?2)",
            (&folder_id, now.as_str()),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projects (id, title, folder_id, sort_key, project_type, status, flagged, created_at, modified_at)
             VALUES (?1, 'v0.1 发布', ?2, 'a0', 'sequential', 'active', 1, ?3, ?3)",
            (&project_id, &folder_id, now.as_str()),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tasks (id, title, project_id, order_mode, sort_key, defer_at, due_at, flagged, estimated_minutes, created_at, modified_at)
             VALUES (?1, '完成 SQLite 迁移单测', ?2, 'sequential', 'a0', ?3, ?4, 0, 30, ?5, ?5)",
            (
                &task_id,
                &project_id,
                defer_at.as_str(),
                due_at.as_str(),
                now.as_str(),
            ),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tags (id, title, sort_key, created_at, modified_at)
             VALUES (?1, 'Rust', 'a0', ?2, ?2)",
            (&tag_id, now.as_str()),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO task_tags (id, task_id, tag_id, sort_key, created_at, modified_at)
             VALUES (?1, ?2, ?3, 'a0', ?4, ?4)",
            (&task_tag_id, &task_id, &tag_id, now.as_str()),
        )
        .unwrap();

        // Perform WAL-safe online backup while source connection is still live.
        storage
            .backup_to(&backup_path)
            .expect("online backup should succeed");
    }

    assert!(backup_path.exists(), "backup file must exist on disk");

    // Verify no temporary staging files remain in the backup directory.
    let backup_entries: BTreeSet<String> = fs::read_dir(backup_path.parent().unwrap())
        .expect("read backup dir")
        .map(|entry| {
            entry
                .expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(
        backup_entries,
        BTreeSet::from(["fovea-snapshot.db".to_string()]),
        "backup directory must not contain leftover .tmp files"
    );

    // Open the backup file completely independently and verify all data survived intact.
    let restored = Storage::open(&backup_path).expect("open backup db independently");
    assert_eq!(restored.schema_version().unwrap(), SCHEMA_VERSION);
    let restored_counts = restored
        .get_workspace_counts_at(
            chrono::NaiveDate::from_ymd_opt(2026, 12, 3)
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap(),
            now.to_datetime(),
        )
        .unwrap();
    assert_eq!(
        restored_counts,
        WorkspaceCounts {
            inbox_tasks: 0,
            active_projects: 1,
            active_tags: 1,
            flagged_tasks: 1,
            forecast_due_tasks: 0,
            due_review_projects: 0,
            schema_version: SCHEMA_VERSION,
        }
    );

    let (title, order_mode, stored_defer, stored_due): (String, String, String, String) = restored
        .connection()
        .query_row(
            "SELECT title, order_mode, defer_at, due_at FROM tasks WHERE id = ?1",
            [&task_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("task row should be intact in backup");
    assert_eq!(title, "完成 SQLite 迁移单测");
    assert_eq!(order_mode, "sequential");
    assert_eq!(stored_defer, "2026-12-04T00:00");
    assert_eq!(stored_due, "2026-12-05T23:59");

    let linked_tag_title: String = restored
        .connection()
        .query_row(
            "SELECT tg.title
             FROM task_tags tt
             JOIN tags tg ON tt.tag_id = tg.id
             WHERE tt.id = ?1 AND tt.deleted_at IS NULL",
            [&task_tag_id],
            |row| row.get(0),
        )
        .expect("task_tags link should be intact in backup");
    assert_eq!(linked_tag_title, "Rust");
}

#[test]
fn atomic_backup_overwrites_existing_target_and_cleans_temp_files_on_failure() {
    let dir = TempDirGuard::new("atomic-backup");
    let source_path = dir.path().join("live.db");
    let backup_dir = dir.path().join("backups");
    let backup_path = backup_dir.join("snapshot.db");
    let now = UtcTimestamp::parse("2026-12-03T08:00:00.000Z").unwrap();

    let storage = Storage::open(&source_path).expect("open source storage");

    // First backup writes to an empty destination.
    storage
        .backup_to(&backup_path)
        .expect("initial backup should succeed");

    // Add a new task and overwrite the existing backup atomically.
    let task_id = Uuid::new_v4().to_string();
    storage
        .connection()
        .execute(
            "INSERT INTO tasks (id, title, sort_key, created_at, modified_at)
             VALUES (?1, '覆盖后新任务', 'a0', ?2, ?2)",
            (&task_id, now.as_str()),
        )
        .unwrap();

    storage
        .backup_to(&backup_path)
        .expect("second backup should atomically replace existing file");

    let backup_entries: BTreeSet<String> = fs::read_dir(&backup_dir)
        .expect("read backup dir")
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        backup_entries,
        BTreeSet::from(["snapshot.db".to_string()]),
        "no temporary files may remain after overwriting backup"
    );

    {
        let restored = Storage::open(&backup_path).expect("open overwritten backup");
        assert_eq!(restored.get_workspace_counts().unwrap().inbox_tasks, 1);
    }

    // Failure path: destination is an existing directory, so atomic rename fails
    // and the staged temporary file must be cleaned up immediately.
    let occupied_dir = backup_dir.join("occupied-dir");
    fs::create_dir_all(&occupied_dir).expect("create occupied dir");

    let err = storage
        .backup_to(&occupied_dir)
        .expect_err("backing up onto an existing directory must fail");
    assert!(matches!(err, CoreError::Io(_)));

    let entries_after_failure: BTreeSet<String> = fs::read_dir(&backup_dir)
        .expect("read backup dir after failure")
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        entries_after_failure
            .iter()
            .all(|name| !name.ends_with(".tmp")),
        "failed backup must clean up staged .tmp file, found: {entries_after_failure:?}"
    );
    assert_eq!(
        entries_after_failure,
        BTreeSet::from(["occupied-dir".to_string(), "snapshot.db".to_string()])
    );

    // Invalid destination paths fail with Validation without creating temp files.
    assert!(matches!(
        storage.backup_to(""),
        Err(CoreError::Validation(_))
    ));
    assert!(matches!(
        storage.backup_to("."),
        Err(CoreError::Validation(_))
    ));
}
