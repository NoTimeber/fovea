use fovea_core::{
    CoreError, CreateFolderInput, CreateProjectInput, CreateTagInput, CreateTaskInput,
    DEFAULT_REVIEW_INTERVAL_DAYS, InsertPosition, OrderMode, ProjectStatus, ProjectType, Storage,
    TagStatus, TaskLifecycleStatus, UpdateFolderInput, UpdateProjectInput, UpdateTagInput,
    UpdateTaskInput, UtcTimestamp, normalize_defer_at, normalize_due_at,
};
use uuid::Uuid;

fn raw_row_timestamps(storage: &Storage, table: &str, id: Uuid) -> (String, Option<String>) {
    let sql = format!("SELECT modified_at, deleted_at FROM {table} WHERE id = ?1");
    storage
        .connection()
        .query_row(&sql, [id.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("row must still exist in SQLite (no physical DELETE)")
}

#[test]
fn folder_crud_reorder_cycle_detection_and_soft_delete_promotion() {
    let mut storage = Storage::open_in_memory().expect("in-memory storage");

    // Reject empty/whitespace title.
    assert!(matches!(
        storage.create_folder(CreateFolderInput {
            title: "   ".to_string(),
            ..Default::default()
        }),
        Err(CoreError::Validation(_))
    ));

    // Create root folders (back and front positioning).
    let work = storage
        .create_folder(CreateFolderInput {
            title: "  工作  ".to_string(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(work.title, "工作");
    assert_eq!(work.created_at, work.modified_at);
    assert!(work.deleted_at.is_none());

    let personal = storage
        .create_folder(CreateFolderInput {
            title: "个人".to_string(),
            position: InsertPosition::Back,
            ..Default::default()
        })
        .unwrap();
    let urgent_area = storage
        .create_folder(CreateFolderInput {
            title: "重点领域".to_string(),
            position: InsertPosition::Front,
            ..Default::default()
        })
        .unwrap();

    let listed = storage.list_active_folders().unwrap();
    let titles: Vec<&str> = listed.iter().map(|f| f.title.as_str()).collect();
    assert_eq!(titles, vec!["重点领域", "工作", "个人"]);

    // Rename advances modified_at strictly.
    let renamed_work = storage
        .update_folder(
            work.id,
            UpdateFolderInput {
                title: Some("研发工作".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(renamed_work.title, "研发工作");
    assert!(renamed_work.modified_at > work.modified_at);

    // Build 3-level nested hierarchy: work -> mid -> leaf.
    let mid = storage
        .create_folder(CreateFolderInput {
            title: "核心引擎".to_string(),
            parent_folder_id: Some(work.id),
            ..Default::default()
        })
        .unwrap();
    let leaf = storage
        .create_folder(CreateFolderInput {
            title: "存储子模块".to_string(),
            parent_folder_id: Some(mid.id),
            ..Default::default()
        })
        .unwrap();

    // Cycle detection: self-parent, direct child cycle, and deep descendant cycle.
    assert!(matches!(
        storage.update_folder(
            work.id,
            UpdateFolderInput {
                parent_folder_id: Some(Some(work.id)),
                ..Default::default()
            }
        ),
        Err(CoreError::Validation(_))
    ));
    assert!(matches!(
        storage.update_folder(
            work.id,
            UpdateFolderInput {
                parent_folder_id: Some(Some(mid.id)),
                ..Default::default()
            }
        ),
        Err(CoreError::Validation(_))
    ));
    assert!(matches!(
        storage.update_folder(
            work.id,
            UpdateFolderInput {
                parent_folder_id: Some(Some(leaf.id)),
                ..Default::default()
            }
        ),
        Err(CoreError::Validation(_))
    ));

    // Reorder root folders: move `personal` before `urgent_area`, then `urgent_area` after `work`.
    let moved_personal = storage
        .reorder_folder(personal.id, None, Some(urgent_area.id))
        .unwrap();
    assert!(moved_personal.modified_at > personal.modified_at);
    let root_order: Vec<Uuid> = storage
        .list_active_folders()
        .unwrap()
        .into_iter()
        .filter(|f| f.parent_folder_id.is_none())
        .map(|f| f.id)
        .collect();
    assert_eq!(root_order, vec![personal.id, urgent_area.id, work.id]);

    let moved_area = storage
        .reorder_folder(urgent_area.id, Some(work.id), None)
        .unwrap();
    assert!(moved_area.modified_at > urgent_area.modified_at);
    let root_order: Vec<Uuid> = storage
        .list_active_folders()
        .unwrap()
        .into_iter()
        .filter(|f| f.parent_folder_id.is_none())
        .map(|f| f.id)
        .collect();
    assert_eq!(root_order, vec![personal.id, work.id, urgent_area.id]);

    // Cross-parent reorder neighbor must be rejected.
    assert!(matches!(
        storage.reorder_folder(mid.id, Some(personal.id), None),
        Err(CoreError::Validation(_))
    ));

    // Place an active project and a completed project inside `mid`.
    let active_proj = storage
        .create_project(CreateProjectInput {
            title: "v0.1 存储重构".to_string(),
            folder_id: Some(mid.id),
            ..Default::default()
        })
        .unwrap();
    let completed_proj = storage
        .create_project(CreateProjectInput {
            title: "已归档调研".to_string(),
            folder_id: Some(mid.id),
            ..Default::default()
        })
        .unwrap();
    let completed_proj = storage
        .update_project(
            completed_proj.id,
            UpdateProjectInput {
                status: Some(ProjectStatus::Completed),
                ..Default::default()
            },
        )
        .unwrap();

    // Soft-delete `mid`: `leaf` and BOTH projects must promote up to `work` (not lost).
    let deleted_mid = storage.soft_delete_folder(mid.id).unwrap();
    assert!(deleted_mid.deleted_at.is_some());
    assert!(deleted_mid.modified_at > mid.modified_at);
    assert_eq!(storage.get_folder(mid.id).unwrap(), None);

    // Confirm soft-delete tombstone still exists in SQLite with advanced modified_at.
    let (raw_mod, raw_del) = raw_row_timestamps(&storage, "folders", mid.id);
    assert_eq!(raw_del.as_deref(), Some(raw_mod.as_str()));
    assert!(raw_mod.as_str() > mid.modified_at.as_str());

    let promoted_leaf = storage
        .get_folder(leaf.id)
        .unwrap()
        .expect("leaf preserved");
    assert_eq!(promoted_leaf.parent_folder_id, Some(work.id));
    assert!(promoted_leaf.modified_at > leaf.modified_at);

    let promoted_active_proj = storage
        .get_project(active_proj.id)
        .unwrap()
        .expect("active project preserved");
    assert_eq!(promoted_active_proj.folder_id, Some(work.id));
    assert!(promoted_active_proj.modified_at > active_proj.modified_at);

    let promoted_completed_proj = storage
        .get_project(completed_proj.id)
        .unwrap()
        .expect("completed project preserved");
    assert_eq!(promoted_completed_proj.folder_id, Some(work.id));
    assert!(promoted_completed_proj.modified_at > completed_proj.modified_at);

    // Soft-delete `work` (a root folder): children promote to root (`None`).
    storage.soft_delete_folder(work.id).unwrap();
    let root_leaf = storage.get_folder(leaf.id).unwrap().unwrap();
    assert_eq!(root_leaf.parent_folder_id, None);
    let root_proj = storage.get_project(active_proj.id).unwrap().unwrap();
    assert_eq!(root_proj.folder_id, None);
}

#[test]
fn project_crud_status_transitions_reorder_counts_and_cascade_soft_delete() {
    let mut storage = Storage::open_in_memory().expect("in-memory storage");

    // Reject zero review interval and blank title.
    assert!(matches!(
        storage.create_project(CreateProjectInput {
            title: "有效标题".to_string(),
            review_interval_days: Some(0),
            ..Default::default()
        }),
        Err(CoreError::Validation(_))
    ));
    assert!(matches!(
        storage.create_project(CreateProjectInput {
            title: "  ".to_string(),
            ..Default::default()
        }),
        Err(CoreError::Validation(_))
    ));

    // Default project creation: 7-day review interval and last_reviewed_at == created_at.
    let proj_seq = storage
        .create_project(CreateProjectInput {
            title: "顺序项目".to_string(),
            note: Some("按步骤推进".to_string()),
            project_type: ProjectType::Sequential,
            defer_at: Some(normalize_defer_at("2026-12-05").unwrap()),
            due_at: Some(normalize_due_at("2026-12-20").unwrap()),
            flagged: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        proj_seq.review_interval_days,
        Some(DEFAULT_REVIEW_INTERVAL_DAYS)
    );
    assert_eq!(proj_seq.last_reviewed_at, Some(proj_seq.created_at.clone()));
    assert_eq!(proj_seq.status, ProjectStatus::Active);
    assert_eq!(proj_seq.project_type, ProjectType::Sequential);
    assert!(proj_seq.completed_at.is_none());
    assert!(proj_seq.dropped_at.is_none());

    let proj_single = storage
        .create_project(CreateProjectInput {
            title: "日常杂务".to_string(),
            project_type: ProjectType::SingleActions,
            review_interval_days: None,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(proj_single.review_interval_days, None);

    let proj_hold = storage
        .create_project(CreateProjectInput {
            title: "长期想法".to_string(),
            project_type: ProjectType::Parallel,
            ..Default::default()
        })
        .unwrap();

    // Status transitions strictly preserve completed_at / dropped_at mutual exclusion.
    let p_hold = storage
        .update_project(
            proj_hold.id,
            UpdateProjectInput {
                status: Some(ProjectStatus::OnHold),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(p_hold.status, ProjectStatus::OnHold);
    assert!(p_hold.completed_at.is_none() && p_hold.dropped_at.is_none());
    assert!(p_hold.modified_at > proj_hold.modified_at);

    let p_done = storage
        .update_project(
            proj_hold.id,
            UpdateProjectInput {
                status: Some(ProjectStatus::Completed),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(p_done.status, ProjectStatus::Completed);
    assert!(p_done.completed_at.is_some());
    assert!(p_done.dropped_at.is_none());
    assert!(p_done.modified_at > p_hold.modified_at);

    let p_dropped = storage
        .update_project(
            proj_hold.id,
            UpdateProjectInput {
                status: Some(ProjectStatus::Dropped),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(p_dropped.status, ProjectStatus::Dropped);
    assert!(p_dropped.completed_at.is_none());
    assert!(p_dropped.dropped_at.is_some());
    assert!(p_dropped.modified_at > p_done.modified_at);

    // Move back to OnHold so we can test open vs closed filtering with a separate completed project.
    storage
        .update_project(
            proj_hold.id,
            UpdateProjectInput {
                status: Some(ProjectStatus::OnHold),
                ..Default::default()
            },
        )
        .unwrap();

    let proj_closed = storage
        .create_project(CreateProjectInput {
            title: "已完成项目".to_string(),
            ..Default::default()
        })
        .unwrap();
    storage
        .update_project(
            proj_closed.id,
            UpdateProjectInput {
                status: Some(ProjectStatus::Completed),
                ..Default::default()
            },
        )
        .unwrap();

    // Add tasks of mixed states to proj_seq to verify remaining_task_count.
    let tag_rust = storage
        .create_tag(CreateTagInput {
            title: "Rust".to_string(),
            ..Default::default()
        })
        .unwrap();
    let t_active_1 = storage
        .create_task(CreateTaskInput {
            title: "步骤一".to_string(),
            project_id: Some(proj_seq.id),
            tag_ids: vec![tag_rust.id],
            ..Default::default()
        })
        .unwrap();
    let t_active_2 = storage
        .create_task(CreateTaskInput {
            title: "步骤二".to_string(),
            project_id: Some(proj_seq.id),
            ..Default::default()
        })
        .unwrap();
    let t_done = storage
        .create_task(CreateTaskInput {
            title: "已完成步骤".to_string(),
            project_id: Some(proj_seq.id),
            ..Default::default()
        })
        .unwrap();
    storage
        .set_task_status(t_done.id, TaskLifecycleStatus::Completed)
        .unwrap();
    let t_dropped = storage
        .create_task(CreateTaskInput {
            title: "已放弃步骤".to_string(),
            project_id: Some(proj_seq.id),
            ..Default::default()
        })
        .unwrap();
    storage
        .set_task_status(t_dropped.id, TaskLifecycleStatus::Dropped)
        .unwrap();

    // Reorder `proj_single` before `proj_seq`.
    storage
        .reorder_project(proj_single.id, None, Some(proj_seq.id))
        .unwrap();

    let open_projects = storage.list_projects(false).unwrap();
    let open_ids: Vec<Uuid> = open_projects.iter().map(|s| s.project.id).collect();
    assert_eq!(open_ids, vec![proj_single.id, proj_seq.id, proj_hold.id]);
    assert_eq!(open_projects[0].remaining_task_count, 0);
    assert_eq!(open_projects[1].remaining_task_count, 2);
    assert_eq!(open_projects[2].remaining_task_count, 0);

    let all_projects = storage.list_projects(true).unwrap();
    assert_eq!(all_projects.len(), 4);
    assert_eq!(all_projects[3].project.id, proj_closed.id);

    // Fetch raw task_tags ID before cascade delete.
    let link_id_str: String = storage
        .connection()
        .query_row(
            "SELECT id FROM task_tags WHERE task_id = ?1 AND tag_id = ?2 AND deleted_at IS NULL",
            (t_active_1.id.to_string(), tag_rust.id.to_string()),
            |row| row.get(0),
        )
        .unwrap();
    let link_id = Uuid::parse_str(&link_id_str).unwrap();
    let (link_mod_before, _) = raw_row_timestamps(&storage, "task_tags", link_id);

    // Cascade soft-delete `proj_seq`: project, all its tasks, and their task_tags are soft-deleted.
    let deleted_proj = storage.soft_delete_project(proj_seq.id).unwrap();
    assert!(deleted_proj.deleted_at.is_some());
    assert!(deleted_proj.modified_at > proj_seq.modified_at);
    assert_eq!(storage.get_project(proj_seq.id).unwrap(), None);
    assert!(
        storage
            .list_project_tasks(proj_seq.id, true)
            .unwrap()
            .is_empty()
    );

    for tid in [t_active_1.id, t_active_2.id, t_done.id, t_dropped.id] {
        let (t_mod, t_del) = raw_row_timestamps(&storage, "tasks", tid);
        assert!(t_del.is_some(), "task {tid} must be soft-deleted");
        assert_eq!(t_del.as_deref(), Some(t_mod.as_str()));
    }
    let (link_mod_after, link_del_after) = raw_row_timestamps(&storage, "task_tags", link_id);
    assert!(
        link_del_after.is_some(),
        "task_tags link must be soft-deleted"
    );
    assert!(link_mod_after > link_mod_before);
}

#[test]
fn tag_crud_unique_title_cycle_detection_and_soft_delete_cascade() {
    let mut storage = Storage::open_in_memory().expect("in-memory storage");

    assert!(matches!(
        storage.create_tag(CreateTagInput {
            title: "   ".to_string(),
            ..Default::default()
        }),
        Err(CoreError::Validation(_))
    ));

    let office = storage
        .create_tag(CreateTagInput {
            title: "  办公室  ".to_string(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(office.title, "办公室");

    // Duplicate active tag title returns friendly Validation error via partial unique index.
    assert!(matches!(
        storage.create_tag(CreateTagInput {
            title: "办公室".to_string(),
            ..Default::default()
        }),
        Err(CoreError::Validation(_))
    ));

    let waiting = storage
        .create_tag(CreateTagInput {
            title: "等待他人".to_string(),
            status: TagStatus::OnHold,
            ..Default::default()
        })
        .unwrap();

    // Renaming another tag onto an existing active tag name fails cleanly.
    assert!(matches!(
        storage.update_tag(
            waiting.id,
            UpdateTagInput {
                title: Some("办公室".to_string()),
                ..Default::default()
            }
        ),
        Err(CoreError::Validation(_))
    ));

    // Nested tags + cycle detection.
    let desk = storage
        .create_tag(CreateTagInput {
            title: "工位".to_string(),
            parent_tag_id: Some(office.id),
            ..Default::default()
        })
        .unwrap();
    let monitor = storage
        .create_tag(CreateTagInput {
            title: "双屏".to_string(),
            parent_tag_id: Some(desk.id),
            ..Default::default()
        })
        .unwrap();

    assert!(matches!(
        storage.update_tag(
            office.id,
            UpdateTagInput {
                parent_tag_id: Some(Some(office.id)),
                ..Default::default()
            }
        ),
        Err(CoreError::Validation(_))
    ));
    assert!(matches!(
        storage.update_tag(
            office.id,
            UpdateTagInput {
                parent_tag_id: Some(Some(monitor.id)),
                ..Default::default()
            }
        ),
        Err(CoreError::Validation(_))
    ));

    // Attach tasks (1 active, 1 completed) to `office` and verify active_task_count.
    let t1 = storage
        .create_task(CreateTaskInput {
            title: "整理桌线".to_string(),
            tag_ids: vec![office.id],
            ..Default::default()
        })
        .unwrap();
    let t2 = storage
        .create_task(CreateTaskInput {
            title: "打印报表".to_string(),
            tag_ids: vec![office.id, waiting.id],
            ..Default::default()
        })
        .unwrap();
    storage
        .set_task_status(t2.id, TaskLifecycleStatus::Completed)
        .unwrap();

    let active_only = storage.list_tags(false).unwrap();
    assert_eq!(active_only.len(), 3);
    assert!(active_only.iter().all(|s| s.tag.id != waiting.id));
    let office_summary = active_only.iter().find(|s| s.tag.id == office.id).unwrap();
    assert_eq!(office_summary.active_task_count, 1);

    let with_on_hold = storage.list_tags(true).unwrap();
    assert_eq!(with_on_hold.len(), 4);

    // Soft-delete `office`: child `desk` promotes to root, `task_tags` soft-deleted,
    // and recreating `"办公室"` succeeds cleanly!
    let deleted_office = storage.soft_delete_tag(office.id).unwrap();
    assert!(deleted_office.deleted_at.is_some());
    assert!(deleted_office.modified_at > office.modified_at);

    let promoted_desk = storage.get_tag(desk.id).unwrap().unwrap();
    assert_eq!(promoted_desk.parent_tag_id, None);
    assert!(promoted_desk.modified_at > desk.modified_at);

    let remaining_active_links: i64 = storage
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM task_tags WHERE tag_id = ?1 AND deleted_at IS NULL",
            [office.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining_active_links, 0);

    let preserved_tombstones: i64 = storage
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM task_tags WHERE tag_id = ?1 AND deleted_at IS NOT NULL",
            [office.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(preserved_tombstones, 2);

    // Task `t1` no longer shows the deleted tag.
    let detail = storage.get_task_detail(t1.id).unwrap().unwrap();
    assert!(detail.tags.is_empty());

    // Recreate `"办公室"` after soft-delete.
    let office_v2 = storage
        .create_tag(CreateTagInput {
            title: "办公室".to_string(),
            ..Default::default()
        })
        .unwrap();
    assert_ne!(office_v2.id, office.id);
}

#[test]
fn task_tags_soft_delete_restore_and_set_task_tags_preserve_tombstones() {
    let mut storage = Storage::open_in_memory().expect("in-memory storage");

    let task = storage
        .create_task(CreateTaskInput {
            title: "撰写设计稿".to_string(),
            ..Default::default()
        })
        .unwrap();
    let t_a = storage
        .create_tag(CreateTagInput {
            title: "电脑".to_string(),
            ..Default::default()
        })
        .unwrap();
    let t_b = storage
        .create_tag(CreateTagInput {
            title: "高精力".to_string(),
            ..Default::default()
        })
        .unwrap();
    let t_c = storage
        .create_tag(CreateTagInput {
            title: "深度工作".to_string(),
            ..Default::default()
        })
        .unwrap();

    // Add tag A twice -> idempotent, returns same link UUID.
    let link_a1 = storage.add_task_tag(task.id, t_a.id).unwrap();
    let link_a2 = storage.add_task_tag(task.id, t_a.id).unwrap();
    assert_eq!(link_a1.id, link_a2.id);

    // Remove tag A -> soft-deleted (not physically removed), modified_at strictly advances.
    assert!(storage.remove_task_tag(task.id, t_a.id).unwrap());
    assert!(!storage.remove_task_tag(task.id, t_a.id).unwrap());
    let (del_mod, del_ts) = raw_row_timestamps(&storage, "task_tags", link_a1.id);
    assert!(del_ts.is_some());
    assert!(del_mod.as_str() > link_a1.modified_at.as_str());

    // Re-add tag A -> restores existing tombstone row with cleared deleted_at and newer modified_at.
    let restored_a = storage.add_task_tag(task.id, t_a.id).unwrap();
    assert_eq!(restored_a.id, link_a1.id);
    assert!(restored_a.deleted_at.is_none());
    assert!(restored_a.modified_at.as_str() > del_mod.as_str());

    // `set_task_tags` deduplicates, orders, soft-deletes removed tags, and restores tombstones.
    let assigned = storage
        .set_task_tags(task.id, &[t_c.id, t_a.id, t_b.id, t_c.id])
        .unwrap();
    let names: Vec<&str> = assigned.iter().map(|t| t.title.as_str()).collect();
    assert_eq!(names, vec!["深度工作", "电脑", "高精力"]);

    let detail = storage.get_task_detail(task.id).unwrap().unwrap();
    let detail_names: Vec<&str> = detail.tags.iter().map(|t| t.title.as_str()).collect();
    assert_eq!(detail_names, vec!["深度工作", "电脑", "高精力"]);

    // Narrow down to only `t_b`: `t_c` and `t_a` become soft-deleted tombstones.
    storage.set_task_tags(task.id, &[t_b.id]).unwrap();
    let (a_mod_removed, a_del_removed) = raw_row_timestamps(&storage, "task_tags", link_a1.id);
    assert!(a_del_removed.is_some());
    assert!(a_mod_removed.as_str() > restored_a.modified_at.as_str());

    // Re-include `t_a` before `t_b`: restores `link_a1` again with monotonically newer modified_at.
    let final_tags = storage.set_task_tags(task.id, &[t_a.id, t_b.id]).unwrap();
    assert_eq!(
        final_tags.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![t_a.id, t_b.id]
    );
    let (a_mod_final, a_del_final) = raw_row_timestamps(&storage, "task_tags", link_a1.id);
    assert!(a_del_final.is_none());
    assert!(a_mod_final > a_mod_removed);

    // Total rows for `(task, t_a)` remain 1 (clean tombstone reuse, zero physical DELETE).
    let pair_count: i64 = storage
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM task_tags WHERE task_id = ?1 AND tag_id = ?2",
            (task.id.to_string(), t_a.id.to_string()),
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(pair_count, 1);
}

#[test]
fn task_crud_subtree_migration_cycle_detection_status_flags_reorder_and_soft_delete() {
    let mut storage = Storage::open_in_memory().expect("in-memory storage");

    let proj_a = storage
        .create_project(CreateProjectInput {
            title: "项目 A".to_string(),
            ..Default::default()
        })
        .unwrap();
    let proj_b = storage
        .create_project(CreateProjectInput {
            title: "项目 B".to_string(),
            ..Default::default()
        })
        .unwrap();
    let tag_dev = storage
        .create_tag(CreateTagInput {
            title: "开发".to_string(),
            ..Default::default()
        })
        .unwrap();

    // Create 3-level hierarchy in Project A: root -> child -> grandchild.
    let root = storage
        .create_task(CreateTaskInput {
            title: "发布准备".to_string(),
            project_id: Some(proj_a.id),
            order_mode: OrderMode::Sequential,
            estimated_minutes: Some(60),
            tag_ids: vec![tag_dev.id],
            ..Default::default()
        })
        .unwrap();

    // Mismatched project on subtask creation is rejected.
    assert!(matches!(
        storage.create_task(CreateTaskInput {
            title: "跨项目子任务".to_string(),
            project_id: Some(proj_b.id),
            parent_task_id: Some(root.id),
            ..Default::default()
        }),
        Err(CoreError::Validation(_))
    ));

    // Omitting project_id on subtask automatically inherits parent's project_id.
    let child = storage
        .create_task(CreateTaskInput {
            title: "构建安装包".to_string(),
            parent_task_id: Some(root.id),
            tag_ids: vec![tag_dev.id],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(child.project_id, Some(proj_a.id));

    let grandchild = storage
        .create_task(CreateTaskInput {
            title: "校验签名".to_string(),
            parent_task_id: Some(child.id),
            tag_ids: vec![tag_dev.id],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(grandchild.project_id, Some(proj_a.id));

    // Parent-task cycle detection: self, child, grandchild all rejected.
    for bad_parent in [root.id, child.id, grandchild.id] {
        assert!(matches!(
            storage.update_task(
                root.id,
                UpdateTaskInput {
                    parent_task_id: Some(Some(bad_parent)),
                    ..Default::default()
                }
            ),
            Err(CoreError::Validation(_))
        ));
    }

    // Moving `root` to Project B migrates the entire subtree atomically with advanced modified_at.
    let moved_root = storage
        .update_task(
            root.id,
            UpdateTaskInput {
                project_id: Some(Some(proj_b.id)),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(moved_root.project_id, Some(proj_b.id));
    assert!(moved_root.modified_at > root.modified_at);

    let moved_child = storage.get_task(child.id).unwrap().unwrap();
    let moved_grandchild = storage.get_task(grandchild.id).unwrap().unwrap();
    assert_eq!(moved_child.project_id, Some(proj_b.id));
    assert_eq!(moved_child.parent_task_id, Some(root.id));
    assert!(moved_child.modified_at > child.modified_at);
    assert_eq!(moved_grandchild.project_id, Some(proj_b.id));
    assert_eq!(moved_grandchild.parent_task_id, Some(child.id));
    assert!(moved_grandchild.modified_at > grandchild.modified_at);

    // Moving `child` directly to Inbox detaches it from `root` and carries `grandchild` to Inbox.
    let inbox_child = storage
        .update_task(
            child.id,
            UpdateTaskInput {
                project_id: Some(None),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(inbox_child.project_id, None);
    assert_eq!(inbox_child.parent_task_id, None);
    let inbox_grandchild = storage.get_task(grandchild.id).unwrap().unwrap();
    assert_eq!(inbox_grandchild.project_id, None);
    assert_eq!(inbox_grandchild.parent_task_id, Some(child.id));

    // 3-way status transitions maintain completed_at / dropped_at mutual exclusion.
    assert_eq!(moved_root.lifecycle_status(), TaskLifecycleStatus::Active);
    let completed_root = storage
        .set_task_status(root.id, TaskLifecycleStatus::Completed)
        .unwrap();
    assert_eq!(
        completed_root.lifecycle_status(),
        TaskLifecycleStatus::Completed
    );
    assert!(completed_root.completed_at.is_some() && completed_root.dropped_at.is_none());
    assert!(completed_root.modified_at > moved_root.modified_at);

    let dropped_root = storage
        .set_task_status(root.id, TaskLifecycleStatus::Dropped)
        .unwrap();
    assert_eq!(
        dropped_root.lifecycle_status(),
        TaskLifecycleStatus::Dropped
    );
    assert!(dropped_root.completed_at.is_none() && dropped_root.dropped_at.is_some());
    assert!(dropped_root.modified_at > completed_root.modified_at);

    let reopened_root = storage
        .set_task_status(root.id, TaskLifecycleStatus::Active)
        .unwrap();
    assert_eq!(
        reopened_root.lifecycle_status(),
        TaskLifecycleStatus::Active
    );
    assert!(reopened_root.completed_at.is_none() && reopened_root.dropped_at.is_none());
    assert!(reopened_root.modified_at > dropped_root.modified_at);

    // Toggle flagged back and forth.
    let flagged_root = storage.toggle_task_flagged(root.id).unwrap();
    assert!(flagged_root.flagged);
    assert!(flagged_root.modified_at > reopened_root.modified_at);
    let unflagged_root = storage.toggle_task_flagged(root.id).unwrap();
    assert!(!unflagged_root.flagged);
    assert!(unflagged_root.modified_at > flagged_root.modified_at);

    // Reorder Inbox tasks (top-level siblings).
    let inbox_b = storage
        .create_task(CreateTaskInput {
            title: "收件箱二".to_string(),
            ..Default::default()
        })
        .unwrap();
    let inbox_top = storage
        .create_task(CreateTaskInput {
            title: "收件箱置顶".to_string(),
            position: InsertPosition::Front,
            ..Default::default()
        })
        .unwrap();
    // Current top-level inbox order: inbox_top, child, inbox_b. Move inbox_b between inbox_top and child.
    storage
        .reorder_task(inbox_b.id, Some(inbox_top.id), Some(child.id))
        .unwrap();
    let inbox_top_level: Vec<Uuid> = storage
        .list_inbox_tasks(false)
        .unwrap()
        .into_iter()
        .filter(|v| v.task.parent_task_id.is_none())
        .map(|v| v.task.id)
        .collect();
    assert_eq!(inbox_top_level, vec![inbox_top.id, inbox_b.id, child.id]);

    // Cascade soft-delete `child`: soft-deletes `child`, `grandchild`, and their active `task_tags`.
    let deleted_child = storage.soft_delete_task(child.id).unwrap();
    assert!(deleted_child.deleted_at.is_some());
    assert_eq!(storage.get_task(child.id).unwrap(), None);
    assert_eq!(storage.get_task(grandchild.id).unwrap(), None);

    let (gc_mod, gc_del) = raw_row_timestamps(&storage, "tasks", grandchild.id);
    assert!(gc_del.is_some());
    assert!(gc_mod.as_str() > inbox_grandchild.modified_at.as_str());

    let remaining_subtree_links: i64 = storage
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM task_tags WHERE task_id IN (?1, ?2) AND deleted_at IS NULL",
            (child.id.to_string(), grandchild.id.to_string()),
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining_subtree_links, 0);
}

#[test]
fn rich_view_queries_inheritance_flagged_and_cjk_search() {
    let mut storage = Storage::open_in_memory().expect("in-memory storage");

    let tag_work = storage
        .create_tag(CreateTagInput {
            title: "工作".to_string(),
            ..Default::default()
        })
        .unwrap();
    let tag_quick = storage
        .create_tag(CreateTagInput {
            title: "5分钟".to_string(),
            ..Default::default()
        })
        .unwrap();

    // Projects covering active flagged, on_hold flagged, completed flagged, dropped flagged, and normal.
    let proj_active_flagged = storage
        .create_project(CreateProjectInput {
            title: "重点发布".to_string(),
            defer_at: Some(normalize_defer_at("2026-12-10").unwrap()),
            due_at: Some(normalize_due_at("2026-12-15").unwrap()),
            flagged: true,
            ..Default::default()
        })
        .unwrap();
    let proj_on_hold_flagged = storage
        .create_project(CreateProjectInput {
            title: "暂缓重要项目".to_string(),
            flagged: true,
            ..Default::default()
        })
        .unwrap();
    storage
        .update_project(
            proj_on_hold_flagged.id,
            UpdateProjectInput {
                status: Some(ProjectStatus::OnHold),
                ..Default::default()
            },
        )
        .unwrap();
    let proj_completed_flagged = storage
        .create_project(CreateProjectInput {
            title: "已完工重点项目".to_string(),
            flagged: true,
            ..Default::default()
        })
        .unwrap();
    storage
        .update_project(
            proj_completed_flagged.id,
            UpdateProjectInput {
                status: Some(ProjectStatus::Completed),
                ..Default::default()
            },
        )
        .unwrap();
    let proj_dropped_flagged = storage
        .create_project(CreateProjectInput {
            title: "已放弃重点项目".to_string(),
            flagged: true,
            ..Default::default()
        })
        .unwrap();
    storage
        .update_project(
            proj_dropped_flagged.id,
            UpdateProjectInput {
                status: Some(ProjectStatus::Dropped),
                ..Default::default()
            },
        )
        .unwrap();
    let proj_normal = storage
        .create_project(CreateProjectInput {
            title: "日常维护".to_string(),
            flagged: false,
            ..Default::default()
        })
        .unwrap();

    // Inbox tasks: 1 active own-flagged, 1 active plain, 1 completed.
    let inbox_flagged = storage
        .create_task(CreateTaskInput {
            title: "准备周会演示".to_string(),
            note: Some("包含 SQLite WAL 里程碑汇报".to_string()),
            flagged: true,
            tag_ids: vec![tag_work.id, tag_quick.id],
            ..Default::default()
        })
        .unwrap();
    let inbox_plain = storage
        .create_task(CreateTaskInput {
            title: "完成 100% 校验".to_string(),
            ..Default::default()
        })
        .unwrap();
    let inbox_done = storage
        .create_task(CreateTaskInput {
            title: "已完成周会纪要".to_string(),
            flagged: true,
            ..Default::default()
        })
        .unwrap();
    storage
        .set_task_status(inbox_done.id, TaskLifecycleStatus::Completed)
        .unwrap();

    // Unflagged task in active flagged project -> inherits flag, latest defer, earliest due!
    let inherited_active = storage
        .create_task(CreateTaskInput {
            title: "整理发布说明".to_string(),
            project_id: Some(proj_active_flagged.id),
            defer_at: Some(normalize_defer_at("2026-12-05").unwrap()), // earlier than project's Dec 10
            due_at: Some(normalize_due_at("2026-12-20").unwrap()), // later than project's Dec 15
            flagged: false,
            tag_ids: vec![tag_work.id],
            ..Default::default()
        })
        .unwrap();

    // Unflagged task in on_hold flagged project -> ALSO included in flagged view!
    let inherited_on_hold = storage
        .create_task(CreateTaskInput {
            title: "补充架构图".to_string(),
            project_id: Some(proj_on_hold_flagged.id),
            flagged: false,
            ..Default::default()
        })
        .unwrap();

    // Unflagged tasks in completed/dropped flagged projects -> MUST NOT appear in flagged view!
    let _in_completed_proj = storage
        .create_task(CreateTaskInput {
            title: "历史收尾任务".to_string(),
            project_id: Some(proj_completed_flagged.id),
            flagged: false,
            ..Default::default()
        })
        .unwrap();
    let _in_dropped_proj = storage
        .create_task(CreateTaskInput {
            title: "放弃项目里的遗留任务".to_string(),
            project_id: Some(proj_dropped_flagged.id),
            flagged: false,
            ..Default::default()
        })
        .unwrap();

    // Flagged parent task -> unflagged child task inside normal project inherits parent flag & tighter due!
    let normal_parent = storage
        .create_task(CreateTaskInput {
            title: "核心重构行动组".to_string(),
            project_id: Some(proj_normal.id),
            defer_at: Some(normalize_defer_at("2026-12-12T08:00").unwrap()),
            due_at: Some(normalize_due_at("2026-12-14T18:00").unwrap()),
            flagged: true,
            ..Default::default()
        })
        .unwrap();
    let normal_child = storage
        .create_task(CreateTaskInput {
            title: "子任务：完成 1000 条基准测试".to_string(),
            parent_task_id: Some(normal_parent.id),
            flagged: false,
            ..Default::default()
        })
        .unwrap();

    // 1. Inbox view
    let inbox_open = storage.list_inbox_tasks(false).unwrap();
    assert_eq!(
        inbox_open.iter().map(|v| v.task.id).collect::<Vec<_>>(),
        vec![inbox_flagged.id, inbox_plain.id]
    );
    assert_eq!(inbox_open[0].project_title, None);
    assert_eq!(inbox_open[0].tags.len(), 2);
    assert_eq!(inbox_open[0].tags[0].title, "工作");
    assert_eq!(inbox_open[0].tags[1].title, "5分钟");

    let inbox_all = storage.list_inbox_tasks(true).unwrap();
    assert_eq!(inbox_all.len(), 3);

    // 2. Project view (exercise &str ID)
    let proj_active_id_str = proj_active_flagged.id.to_string();
    let proj_tasks = storage
        .list_project_tasks(proj_active_id_str.as_str(), false)
        .unwrap();
    assert_eq!(proj_tasks.len(), 1);
    let view = &proj_tasks[0];
    assert_eq!(view.task.id, inherited_active.id);
    assert_eq!(view.project_title.as_deref(), Some("重点发布"));
    assert_eq!(
        view.effective
            .effective_defer_at
            .as_ref()
            .map(|d| d.as_str()),
        Some("2026-12-10T00:00")
    );
    assert_eq!(
        view.effective.effective_due_at.as_ref().map(|d| d.as_str()),
        Some("2026-12-15T23:59")
    );
    assert!(!view.effective.own_flagged);
    assert!(view.effective.inherited_flagged);
    assert!(view.effective.effective_flagged);

    // 3. Tag view (exercise &str ID)
    let tag_work_id_str = tag_work.id.to_string();
    let tag_work_tasks = storage
        .list_tag_tasks(tag_work_id_str.as_str(), false)
        .unwrap();
    let tag_work_ids: Vec<Uuid> = tag_work_tasks.iter().map(|v| v.task.id).collect();
    assert_eq!(tag_work_ids.len(), 2);
    assert!(tag_work_ids.contains(&inbox_flagged.id));
    assert!(tag_work_ids.contains(&inherited_active.id));
    // Full tag list on each hydrated item is preserved (not filtered down to only tag_work).
    let inbox_in_tag = tag_work_tasks
        .iter()
        .find(|v| v.task.id == inbox_flagged.id)
        .unwrap();
    assert_eq!(inbox_in_tag.tags.len(), 2);

    // 4. Flagged view: direct + active project + on_hold project + ancestor task; excludes completed/dropped projects!
    let flagged_open = storage.list_flagged_tasks(false).unwrap();
    let flagged_open_ids: Vec<Uuid> = flagged_open.iter().map(|v| v.task.id).collect();
    assert_eq!(flagged_open_ids.len(), 5);
    for expected in [
        inbox_flagged.id,
        inherited_active.id,
        inherited_on_hold.id,
        normal_parent.id,
        normal_child.id,
    ] {
        assert!(
            flagged_open_ids.contains(&expected),
            "expected flagged task {expected} in list_flagged_tasks(false)"
        );
    }

    // Sidebar workspace count matches list_flagged_tasks(false).len() exactly!
    let counts = storage.get_workspace_counts().unwrap();
    assert_eq!(counts.flagged_tasks, flagged_open.len() as u64);
    assert_eq!(counts.inbox_tasks, inbox_open.len() as u64);

    // Including closed tasks also surfaces `inbox_done` (own-flagged completed task).
    let flagged_all = storage.list_flagged_tasks(true).unwrap();
    assert_eq!(flagged_all.len(), 6);
    assert!(flagged_all.iter().any(|v| v.task.id == inbox_done.id));

    // 5. Task detail lookup (Uuid, String/&str, absent, invalid UUID string)
    let child_id_str = normal_child.id.to_string();
    let child_detail = storage
        .get_task_detail(child_id_str.as_str())
        .unwrap()
        .expect("child task detail");
    assert_eq!(child_detail.project_title.as_deref(), Some("日常维护"));
    assert!(!child_detail.effective.own_flagged);
    assert!(child_detail.effective.inherited_flagged);
    assert!(child_detail.effective.effective_flagged);
    assert_eq!(
        child_detail
            .effective
            .effective_defer_at
            .as_ref()
            .map(|d| d.as_str()),
        Some("2026-12-12T08:00")
    );
    assert_eq!(
        child_detail
            .effective
            .effective_due_at
            .as_ref()
            .map(|d| d.as_str()),
        Some("2026-12-14T18:00")
    );
    assert_eq!(storage.get_task_detail(Uuid::new_v4()).unwrap(), None);
    assert!(matches!(
        storage.get_task_detail("not-a-valid-uuid"),
        Err(CoreError::Validation(_))
    ));

    // 6. CJK & case-insensitive substring search across title & note
    assert!(storage.search_tasks("   ", true).unwrap().is_empty());

    let zh_open = storage.search_tasks("周会", false).unwrap();
    assert_eq!(zh_open.len(), 1);
    assert_eq!(zh_open[0].task.id, inbox_flagged.id);

    let zh_all = storage.search_tasks("周会", true).unwrap();
    assert_eq!(zh_all.len(), 2);

    // Note substring match (case-insensitive ASCII + Chinese).
    let note_match = storage.search_tasks("sqlite wal", false).unwrap();
    assert_eq!(note_match.len(), 1);
    assert_eq!(note_match[0].task.id, inbox_flagged.id);

    // Literal '%' must not act as SQL LIKE wildcard (matches "100%", not "1000").
    let percent_match = storage.search_tasks("100%", false).unwrap();
    assert_eq!(percent_match.len(), 1);
    assert_eq!(percent_match[0].task.id, inbox_plain.id);
}

#[test]
fn tied_sort_keys_break_ties_deterministically_and_rebalance_on_reorder() {
    let mut storage = Storage::open_in_memory().expect("in-memory storage");

    let t1 = UtcTimestamp::parse("2026-12-03T08:00:00.000Z").unwrap();
    let t2 = UtcTimestamp::parse("2026-12-03T08:00:01.000Z").unwrap();

    // Deliberately insert 3 Inbox rows with identical sort_key "a0" (simulating cross-device merge).
    let id_early = Uuid::parse_str("00000000-0000-4000-8000-000000000003").unwrap();
    let id_same_a = Uuid::parse_str("00000000-0000-4000-8000-000000000001").unwrap();
    let id_same_b = Uuid::parse_str("00000000-0000-4000-8000-000000000002").unwrap();

    for (id, title, created) in [
        (id_same_b, "同刻 B", t2.as_str()),
        (id_early, "最早", t1.as_str()),
        (id_same_a, "同刻 A", t2.as_str()),
    ] {
        storage
            .connection()
            .execute(
                "INSERT INTO tasks (id, title, sort_key, created_at, modified_at)
                 VALUES (?1, ?2, 'a0', ?3, ?3)",
                (id.to_string(), title, created),
            )
            .unwrap();
    }

    // Deterministic tie-breaker: sort_key ASC, created_at ASC, id ASC.
    let initial_order: Vec<Uuid> = storage
        .list_inbox_tasks(false)
        .unwrap()
        .into_iter()
        .map(|v| v.task.id)
        .collect();
    assert_eq!(initial_order, vec![id_early, id_same_a, id_same_b]);

    // Reordering `id_same_b` between `id_early` and `id_same_a` (whose sort_keys are tied "a0")
    // cleanly rebalances sibling keys and updates modified_at without failing.
    storage
        .reorder_task(id_same_b, Some(id_early), Some(id_same_a))
        .unwrap();

    let reordered: Vec<Uuid> = storage
        .list_inbox_tasks(false)
        .unwrap()
        .into_iter()
        .map(|v| v.task.id)
        .collect();
    assert_eq!(reordered, vec![id_early, id_same_b, id_same_a]);
}

#[test]
fn operations_on_soft_deleted_or_missing_entities_return_not_found() {
    let mut storage = Storage::open_in_memory().expect("in-memory storage");

    let folder = storage
        .create_folder(CreateFolderInput {
            title: "临时文件夹".to_string(),
            ..Default::default()
        })
        .unwrap();
    let project = storage
        .create_project(CreateProjectInput {
            title: "临时项目".to_string(),
            folder_id: Some(folder.id),
            ..Default::default()
        })
        .unwrap();
    let tag = storage
        .create_tag(CreateTagInput {
            title: "临时标签".to_string(),
            ..Default::default()
        })
        .unwrap();
    let task = storage
        .create_task(CreateTaskInput {
            title: "临时任务".to_string(),
            project_id: Some(project.id),
            tag_ids: vec![tag.id],
            ..Default::default()
        })
        .unwrap();

    storage.soft_delete_task(task.id).unwrap();
    storage.soft_delete_tag(tag.id).unwrap();
    storage.soft_delete_project(project.id).unwrap();
    storage.soft_delete_folder(folder.id).unwrap();

    assert!(matches!(
        storage.soft_delete_folder(folder.id),
        Err(CoreError::NotFound(_))
    ));
    assert!(matches!(
        storage.update_project(project.id, UpdateProjectInput::default()),
        Err(CoreError::NotFound(_))
    ));
    assert!(matches!(
        storage.update_tag(tag.id, UpdateTagInput::default()),
        Err(CoreError::NotFound(_))
    ));
    assert!(matches!(
        storage.set_task_status(task.id, TaskLifecycleStatus::Completed),
        Err(CoreError::NotFound(_))
    ));
    assert!(matches!(
        storage.toggle_task_flagged(task.id),
        Err(CoreError::NotFound(_))
    ));
    assert!(matches!(
        storage.add_task_tag(task.id, tag.id),
        Err(CoreError::NotFound(_))
    ));

    assert_eq!(storage.get_task_detail(task.id).unwrap(), None);
    assert!(
        storage
            .list_project_tasks(project.id, true)
            .unwrap()
            .is_empty()
    );
    assert!(storage.list_tag_tasks(tag.id, true).unwrap().is_empty());
}

#[test]
fn batch_hydration_scales_across_sql_in_chunk_boundaries() {
    let mut storage = Storage::open_in_memory().expect("in-memory storage");

    let proj = storage
        .create_project(CreateProjectInput {
            title: "大批量项目".to_string(),
            flagged: true,
            due_at: Some(normalize_due_at("2026-12-31").unwrap()),
            ..Default::default()
        })
        .unwrap();
    let tag = storage
        .create_tag(CreateTagInput {
            title: "批量".to_string(),
            ..Default::default()
        })
        .unwrap();

    // Exceed SQL_IN_CHUNK_SIZE (500) to exercise multi-chunk tag & project batch hydration.
    let total = 550usize;
    for i in 0..total {
        storage
            .create_task(CreateTaskInput {
                title: format!("任务 #{i:03}"),
                project_id: Some(proj.id),
                tag_ids: vec![tag.id],
                ..Default::default()
            })
            .unwrap();
    }

    let views = storage.list_project_tasks(proj.id, false).unwrap();
    assert_eq!(views.len(), total);
    assert_eq!(views[0].task.title, "任务 #000");
    assert_eq!(views[total - 1].task.title, "任务 #549");
    assert!(views.iter().all(|v| {
        v.project_title.as_deref() == Some("大批量项目")
            && v.tags.len() == 1
            && v.tags[0].id == tag.id
            && v.effective.inherited_flagged
            && v.effective.effective_due_at.as_ref().map(|d| d.as_str()) == Some("2026-12-31T23:59")
    }));
}
