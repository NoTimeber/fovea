//! Integration tests for custom perspective storage (`F-53`): CRUD, ordering, validation,
//! soft deletion, the whole-workspace task query perspectives filter, and JSON round trips.

use std::collections::{BTreeSet, HashMap};
use std::ffi::c_void;
use std::fmt::Debug;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{NaiveDate, NaiveDateTime};
use fovea_core::{
    BlockReason, CoreError, CoreResult, CreatePerspectiveInput, CreateProjectInput, CreateTagInput,
    CreateTaskInput, InsertPosition, MAX_PERSPECTIVE_KEY_CHARS, OrderMode, Perspective,
    ProjectStatus, ProjectType, SortOrder, Storage, TagStatus, TaskAvailability, TaskItemView,
    TaskLifecycleStatus, TaskViewFilter, UpdatePerspectiveInput, UpdateProjectInput, UtcTimestamp,
    generate_n_sort_keys_between, is_valid_sort_key, normalize_defer_at, normalize_due_at,
};
use rusqlite::ffi;
use uuid::Uuid;

// Storage validates rules through the perspective engine, so these follow its versioned format
// (see `fovea_core::PerspectiveRule::to_json_string`).
const TODAY_RULES: &str = r#"{"version":1,"rule":{"kind":"all","rules":[{"kind":"status","is":"available"},{"kind":"date","field":"due","match":"next_days","days":0}]}}"#;

/// A valid rule document that differs for different labels, so tests can tell updates apart.
fn rules_json(label: &str) -> String {
    let minutes = label.bytes().fold(1u32, |acc, b| {
        acc.wrapping_mul(31).wrapping_add(u32::from(b)) % 10_000 + 1
    });
    format!(r#"{{"version":1,"rule":{{"kind":"estimate","match":"at_most","minutes":{minutes}}}}}"#)
}

fn dt(y: i32, m: u32, d: u32, h: u32, min: u32) -> NaiveDateTime {
    NaiveDate::from_ymd_opt(y, m, d)
        .unwrap()
        .and_hms_opt(h, min, 0)
        .unwrap()
}

fn new_perspective(storage: &mut Storage, title: &str) -> Perspective {
    storage
        .create_perspective(CreatePerspectiveInput {
            title: title.to_string(),
            filter_rules_json: rules_json(title),
            ..Default::default()
        })
        .expect("create perspective")
}

fn listed_ids(storage: &Storage) -> Vec<Uuid> {
    storage
        .list_perspectives()
        .expect("list perspectives")
        .into_iter()
        .map(|p| p.id)
        .collect()
}

fn row_count(storage: &Storage) -> i64 {
    storage
        .connection()
        .query_row("SELECT COUNT(*) FROM perspectives", [], |row| row.get(0))
        .expect("count perspectives")
}

fn raw_timestamps(storage: &Storage, id: Uuid) -> (String, Option<String>) {
    storage
        .connection()
        .query_row(
            "SELECT modified_at, deleted_at FROM perspectives WHERE id = ?1",
            [id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("row must still exist in SQLite (no physical DELETE)")
}

fn expect_validation<T: Debug>(result: CoreResult<T>, what: &str) {
    match result {
        Err(CoreError::Validation(_)) => {}
        other => panic!("{what}: expected a validation error, got {other:?}"),
    }
}

fn expect_not_found<T: Debug>(result: CoreResult<T>, what: &str) {
    match result {
        Err(CoreError::NotFound(_)) => {}
        other => panic!("{what}: expected a not-found error, got {other:?}"),
    }
}

fn assert_sort_keys_strictly_increase(storage: &Storage) {
    let listed = storage.list_perspectives().expect("list perspectives");
    for perspective in &listed {
        assert!(
            is_valid_sort_key(&perspective.sort_key),
            "'{}' has a non-canonical sort_key '{}'",
            perspective.title,
            perspective.sort_key
        );
    }
    for pair in listed.windows(2) {
        assert!(
            pair[0].sort_key < pair[1].sort_key,
            "sort keys must strictly increase: '{}' ({}) then '{}' ({})",
            pair[0].title,
            pair[0].sort_key,
            pair[1].title,
            pair[1].sort_key
        );
    }
}

// ===========================================================================
// CRUD
// ===========================================================================

#[test]
fn create_get_and_list_round_trip_with_normalization() {
    let mut storage = Storage::open_in_memory().unwrap();

    let today = storage
        .create_perspective(CreatePerspectiveInput {
            title: "  今天可做  ".to_string(),
            icon: Some(" ☀ ".to_string()),
            filter_rules_json: format!("\n  {TODAY_RULES}  \n"),
            group_by: Some("  project ".to_string()),
            sort_by: Some("due".to_string()),
            sort_order: SortOrder::Desc,
            position: InsertPosition::Back,
        })
        .unwrap();

    assert_eq!(today.title, "今天可做");
    assert_eq!(today.icon.as_deref(), Some("☀"));
    assert_eq!(
        today.filter_rules_json, TODAY_RULES,
        "rules are stored verbatim apart from surrounding whitespace"
    );
    assert_eq!(today.group_by.as_deref(), Some("project"));
    assert_eq!(today.sort_by.as_deref(), Some("due"));
    assert_eq!(today.sort_order, SortOrder::Desc);
    assert_eq!(today.created_at, today.modified_at);
    assert!(today.deleted_at.is_none());
    assert!(is_valid_sort_key(&today.sort_key));

    // Typed and string ids resolve to the same stored row.
    assert_eq!(
        storage.get_perspective(today.id).unwrap().as_ref(),
        Some(&today)
    );
    assert_eq!(
        storage
            .get_perspective(today.id.to_string())
            .unwrap()
            .as_ref(),
        Some(&today)
    );
    assert_eq!(
        storage
            .get_perspective(today.id.to_string().as_str())
            .unwrap()
            .as_ref(),
        Some(&today)
    );

    // Duplicate titles are allowed; a blank icon means "no icon"; absent grouping/sorting stay NULL.
    let duplicate = storage
        .create_perspective(CreatePerspectiveInput {
            title: "今天可做".to_string(),
            icon: Some("   ".to_string()),
            filter_rules_json: rules_json("副本"),
            ..Default::default()
        })
        .unwrap();
    assert_ne!(duplicate.id, today.id);
    assert_eq!(duplicate.title, today.title);
    assert_eq!(duplicate.icon, None);
    assert_eq!(duplicate.group_by, None);
    assert_eq!(duplicate.sort_by, None);
    assert_eq!(duplicate.sort_order, SortOrder::Asc);

    let raw: (Option<String>, Option<String>, Option<String>, String) = storage
        .connection()
        .query_row(
            "SELECT icon, group_by, sort_by, sort_order FROM perspectives WHERE id = ?1",
            [duplicate.id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(raw, (None, None, None, "asc".to_string()));

    assert_eq!(
        storage.list_perspectives().unwrap(),
        vec![today.clone(), duplicate.clone()]
    );

    assert_eq!(storage.get_perspective(Uuid::new_v4()).unwrap(), None);
    expect_validation(storage.get_perspective("not-a-uuid"), "malformed id");
}

#[test]
fn update_applies_partial_changes_and_distinguishes_clear_from_unchanged() {
    let mut storage = Storage::open_in_memory().unwrap();
    let original = storage
        .create_perspective(CreatePerspectiveInput {
            title: "本周回顾".to_string(),
            icon: Some("📋".to_string()),
            filter_rules_json: rules_json("回顾"),
            group_by: Some("project".to_string()),
            sort_by: Some("due".to_string()),
            sort_order: SortOrder::Asc,
            position: InsertPosition::Back,
        })
        .unwrap();

    // Title only: every other column is left alone.
    let renamed = storage
        .update_perspective(
            original.id,
            UpdatePerspectiveInput {
                title: Some("  每周回顾 ".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(renamed.title, "每周回顾");
    assert!(renamed.modified_at > original.modified_at);
    assert_eq!(
        Perspective {
            title: original.title.clone(),
            modified_at: original.modified_at.clone(),
            ..renamed.clone()
        },
        original
    );

    // Replace the whole query configuration at once.
    let requeried = storage
        .update_perspective(
            original.id,
            UpdatePerspectiveInput {
                filter_rules_json: Some(format!("  {}  ", rules_json("复盘"))),
                group_by: Some(Some(" tag ".to_string())),
                sort_by: Some(Some("title".to_string())),
                sort_order: Some(SortOrder::Desc),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(requeried.filter_rules_json, rules_json("复盘"));
    assert_eq!(requeried.group_by.as_deref(), Some("tag"));
    assert_eq!(requeried.sort_by.as_deref(), Some("title"));
    assert_eq!(requeried.sort_order, SortOrder::Desc);
    assert_eq!(requeried.title, "每周回顾");
    assert_eq!(requeried.icon.as_deref(), Some("📋"));
    assert!(requeried.modified_at > renamed.modified_at);

    // `Some(None)` clears a nullable column; `None` leaves it unchanged.
    let cleared = storage
        .update_perspective(
            original.id,
            UpdatePerspectiveInput {
                icon: Some(None),
                group_by: Some(None),
                sort_by: Some(None),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(cleared.icon, None);
    assert_eq!(cleared.group_by, None);
    assert_eq!(cleared.sort_by, None);
    assert_eq!(cleared.sort_order, SortOrder::Desc);
    assert_eq!(cleared.filter_rules_json, rules_json("复盘"));

    // Setting a blank icon is the same as clearing it.
    let reiconed = storage
        .update_perspective(
            original.id,
            UpdatePerspectiveInput {
                icon: Some(Some(" ".to_string())),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(reiconed.icon, None);

    // An empty update still counts as an edit, exactly like the other repositories.
    let touched = storage
        .update_perspective(original.id, UpdatePerspectiveInput::default())
        .unwrap();
    assert!(touched.modified_at > reiconed.modified_at);
    assert_eq!(
        Perspective {
            modified_at: reiconed.modified_at.clone(),
            ..touched.clone()
        },
        reiconed
    );

    assert_eq!(
        storage.get_perspective(original.id).unwrap(),
        Some(touched.clone())
    );
    assert_eq!(touched.created_at, original.created_at);
    assert_eq!(touched.sort_key, original.sort_key);
}

#[test]
fn invalid_input_is_rejected_and_leaves_rows_untouched() {
    let mut storage = Storage::open_in_memory().unwrap();
    let too_long = "k".repeat(MAX_PERSPECTIVE_KEY_CHARS + 1);
    let valid = |title: &str| CreatePerspectiveInput {
        title: title.to_string(),
        filter_rules_json: rules_json(title),
        ..Default::default()
    };

    let bad_creates = vec![
        (
            "blank title",
            CreatePerspectiveInput {
                title: " \t ".to_string(),
                ..valid("x")
            },
        ),
        (
            "missing rules",
            CreatePerspectiveInput {
                filter_rules_json: String::new(),
                ..valid("x")
            },
        ),
        (
            "malformed rules",
            CreatePerspectiveInput {
                filter_rules_json: r#"{"match":"#.to_string(),
                ..valid("x")
            },
        ),
        (
            "array rules",
            CreatePerspectiveInput {
                filter_rules_json: "[]".to_string(),
                ..valid("x")
            },
        ),
        (
            "string rules",
            CreatePerspectiveInput {
                filter_rules_json: r#""all""#.to_string(),
                ..valid("x")
            },
        ),
        (
            "null rules",
            CreatePerspectiveInput {
                filter_rules_json: "null".to_string(),
                ..valid("x")
            },
        ),
        (
            "blank group_by",
            CreatePerspectiveInput {
                group_by: Some("  ".to_string()),
                ..valid("x")
            },
        ),
        (
            "overlong sort_by",
            CreatePerspectiveInput {
                sort_by: Some(too_long.clone()),
                ..valid("x")
            },
        ),
    ];
    for (what, input) in bad_creates {
        expect_validation(storage.create_perspective(input), what);
    }
    assert_eq!(
        row_count(&storage),
        0,
        "failed creates must not insert rows"
    );

    // The key limit counts characters, not bytes: a key of exactly the limit in CJK characters
    // (three bytes each) passes the length check and is then rejected by the engine because it
    // does not name a supported grouping.
    let cjk_key = "分".repeat(MAX_PERSPECTIVE_KEY_CHARS);
    let err = storage
        .create_perspective(CreatePerspectiveInput {
            group_by: Some(cjk_key),
            ..valid("边界")
        })
        .expect_err("an unknown grouping key must be rejected");
    let message = err.to_string();
    assert!(matches!(err, CoreError::Validation(_)), "{message}");
    assert!(
        !message.contains("at most"),
        "a key within the character limit must not fail the length check: {message}"
    );
    assert_eq!(
        row_count(&storage),
        0,
        "a rejected grouping key must not insert a row"
    );
    let snapshot = storage.create_perspective(valid("边界")).unwrap();

    let bad_updates = vec![
        (
            "blank title",
            UpdatePerspectiveInput {
                title: Some("   ".to_string()),
                ..Default::default()
            },
        ),
        (
            "empty rules",
            UpdatePerspectiveInput {
                filter_rules_json: Some(String::new()),
                ..Default::default()
            },
        ),
        (
            "malformed rules",
            UpdatePerspectiveInput {
                filter_rules_json: Some("{".to_string()),
                ..Default::default()
            },
        ),
        (
            "array rules",
            UpdatePerspectiveInput {
                filter_rules_json: Some(r#"[{"field":"flagged"}]"#.to_string()),
                ..Default::default()
            },
        ),
        (
            "blank sort_by",
            UpdatePerspectiveInput {
                sort_by: Some(Some(" ".to_string())),
                ..Default::default()
            },
        ),
        (
            "overlong group_by",
            UpdatePerspectiveInput {
                group_by: Some(Some(too_long.clone())),
                ..Default::default()
            },
        ),
        (
            "valid title bundled with invalid rules",
            UpdatePerspectiveInput {
                title: Some("新标题".to_string()),
                icon: Some(Some("🆕".to_string())),
                filter_rules_json: Some("42".to_string()),
                ..Default::default()
            },
        ),
    ];
    for (what, input) in bad_updates {
        expect_validation(storage.update_perspective(snapshot.id, input), what);
        assert_eq!(
            storage.get_perspective(snapshot.id).unwrap().as_ref(),
            Some(&snapshot),
            "{what}: the row must be untouched, modified_at included"
        );
    }
    assert_eq!(row_count(&storage), 1);

    expect_not_found(
        storage.update_perspective(
            Uuid::new_v4(),
            UpdatePerspectiveInput {
                title: Some("不存在".to_string()),
                ..Default::default()
            },
        ),
        "unknown id",
    );
}

#[test]
fn title_and_icon_edits_tolerate_stored_rules_that_no_longer_validate() {
    let mut storage = Storage::open_in_memory().unwrap();
    let legacy = new_perspective(&mut storage, "旧透视");
    // Simulate a row written by another build and merged in by an import.
    storage
        .connection()
        .execute(
            "UPDATE perspectives SET filter_rules_json = 'legacy rule text' WHERE id = ?1",
            [legacy.id.to_string()],
        )
        .unwrap();

    let renamed = storage
        .update_perspective(
            legacy.id,
            UpdatePerspectiveInput {
                title: Some("旧透视（待修复）".to_string()),
                icon: Some(Some("⚠".to_string())),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(renamed.filter_rules_json, "legacy rule text");

    // Changing any part of the query configuration validates the merged result as a whole.
    expect_validation(
        storage.update_perspective(
            legacy.id,
            UpdatePerspectiveInput {
                sort_order: Some(SortOrder::Desc),
                ..Default::default()
            },
        ),
        "sort change over unparsable stored rules",
    );
    assert_eq!(storage.get_perspective(legacy.id).unwrap(), Some(renamed));

    let repaired = storage
        .update_perspective(
            legacy.id,
            UpdatePerspectiveInput {
                filter_rules_json: Some(rules_json("修复")),
                sort_order: Some(SortOrder::Desc),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(repaired.filter_rules_json, rules_json("修复"));
    assert_eq!(repaired.sort_order, SortOrder::Desc);
}

// ===========================================================================
// Ordering
// ===========================================================================

#[test]
fn list_order_follows_sort_key_and_supports_reorder_and_single_steps() {
    let mut storage = Storage::open_in_memory().unwrap();
    let a = new_perspective(&mut storage, "A 今日");
    let b = new_perspective(&mut storage, "B 本周");
    let c = storage
        .create_perspective(CreatePerspectiveInput {
            title: "C 置顶".to_string(),
            filter_rules_json: rules_json("C"),
            position: InsertPosition::Front,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(listed_ids(&storage), vec![c.id, a.id, b.id]);

    let b_moved = storage.reorder_perspective(b.id, None, Some(c.id)).unwrap();
    assert!(b_moved.modified_at > b.modified_at);
    assert_eq!(listed_ids(&storage), vec![b.id, c.id, a.id]);

    let a_up = storage.move_perspective_up(a.id).unwrap();
    assert!(a_up.modified_at > a.modified_at);
    assert_eq!(listed_ids(&storage), vec![b.id, a.id, c.id]);

    let b_down = storage.move_perspective_down(b.id).unwrap();
    assert!(b_down.modified_at > b_moved.modified_at);
    assert_eq!(listed_ids(&storage), vec![a.id, b.id, c.id]);

    // At either edge a single step is a no-op that writes nothing.
    let a_now = storage.get_perspective(a.id).unwrap().unwrap();
    let c_now = storage.get_perspective(c.id).unwrap().unwrap();
    assert_eq!(storage.move_perspective_up(a.id).unwrap(), a_now);
    assert_eq!(storage.move_perspective_down(c.id).unwrap(), c_now);
    assert_eq!(storage.get_perspective(a.id).unwrap(), Some(a_now));
    assert_eq!(storage.get_perspective(c.id).unwrap(), Some(c_now));
    assert_eq!(listed_ids(&storage), vec![a.id, b.id, c.id]);

    expect_validation(
        storage.reorder_perspective(a.id, Some(a.id), None),
        "self as neighbor",
    );
    expect_validation(
        storage.reorder_perspective(a.id, Some(Uuid::new_v4()), None),
        "unknown neighbor",
    );
    expect_validation(
        storage.reorder_perspective(a.id, Some(c.id), Some(b.id)),
        "neighbors in the wrong order",
    );
    expect_not_found(storage.move_perspective_up(Uuid::new_v4()), "unknown id");
    expect_not_found(
        storage.reorder_perspective(Uuid::new_v4(), None, None),
        "unknown id",
    );

    assert_eq!(listed_ids(&storage), vec![a.id, b.id, c.id]);
    assert_sort_keys_strictly_increase(&storage);
}

#[test]
fn single_steps_rebalance_when_sort_keys_collide() {
    let mut storage = Storage::open_in_memory().unwrap();
    for title in ["甲", "乙", "丙"] {
        new_perspective(&mut storage, title);
    }
    // Merged imports can leave rows sharing a sort_key; order then falls back to (created_at, id).
    storage
        .connection()
        .execute("UPDATE perspectives SET sort_key = 'a0'", [])
        .unwrap();
    let before = listed_ids(&storage);

    storage.move_perspective_down(before[0]).unwrap();
    assert_eq!(listed_ids(&storage), vec![before[1], before[0], before[2]]);
    assert_sort_keys_strictly_increase(&storage);

    storage.move_perspective_up(before[2]).unwrap();
    assert_eq!(listed_ids(&storage), vec![before[1], before[2], before[0]]);
    assert_sort_keys_strictly_increase(&storage);
}

// ===========================================================================
// Soft delete & modified_at
// ===========================================================================

#[test]
fn soft_deleted_perspectives_disappear_and_reject_further_edits() {
    let mut storage = Storage::open_in_memory().unwrap();
    let a = new_perspective(&mut storage, "保留一");
    let b = new_perspective(&mut storage, "将删除");
    let c = new_perspective(&mut storage, "保留二");

    let deleted = storage.soft_delete_perspective(b.id).unwrap();
    assert!(deleted.modified_at > b.modified_at);
    assert_eq!(deleted.deleted_at.as_ref(), Some(&deleted.modified_at));
    assert_eq!(
        Perspective {
            modified_at: b.modified_at.clone(),
            deleted_at: None,
            ..deleted.clone()
        },
        b
    );

    assert_eq!(storage.get_perspective(b.id).unwrap(), None);
    assert_eq!(listed_ids(&storage), vec![a.id, c.id]);
    let tombstone = raw_timestamps(&storage, b.id);
    assert_eq!(tombstone.0, deleted.modified_at.as_str());
    assert_eq!(tombstone.1.as_deref(), Some(deleted.modified_at.as_str()));

    expect_not_found(
        storage.update_perspective(
            b.id,
            UpdatePerspectiveInput {
                title: Some("复活".to_string()),
                ..Default::default()
            },
        ),
        "update a deleted perspective",
    );
    expect_not_found(
        storage.reorder_perspective(b.id, None, Some(a.id)),
        "reorder a deleted perspective",
    );
    expect_not_found(storage.move_perspective_up(b.id), "move a deleted one up");
    expect_not_found(
        storage.move_perspective_down(b.id),
        "move a deleted one down",
    );
    expect_not_found(storage.soft_delete_perspective(b.id), "delete twice");
    expect_validation(
        storage.reorder_perspective(c.id, None, Some(b.id)),
        "deleted perspective as neighbor",
    );
    assert_eq!(
        raw_timestamps(&storage, b.id),
        tombstone,
        "rejected edits must not touch the tombstone"
    );

    // The survivors keep working around the gap.
    storage.move_perspective_up(c.id).unwrap();
    assert_eq!(listed_ids(&storage), vec![c.id, a.id]);
    let d = new_perspective(&mut storage, "新增");
    assert_eq!(listed_ids(&storage), vec![c.id, a.id, d.id]);
    assert_eq!(row_count(&storage), 4);
}

#[test]
fn modified_at_strictly_advances_on_every_kind_of_edit() {
    let mut storage = Storage::open_in_memory().unwrap();
    let neighbor = new_perspective(&mut storage, "邻居");
    let p = new_perspective(&mut storage, "主角");

    let update = |storage: &mut Storage, input: UpdatePerspectiveInput| {
        storage.update_perspective(p.id, input).unwrap()
    };
    let steps = vec![
        ("create", p.clone()),
        (
            "rename",
            update(
                &mut storage,
                UpdatePerspectiveInput {
                    title: Some("主角 v2".to_string()),
                    ..Default::default()
                },
            ),
        ),
        (
            "set icon",
            update(
                &mut storage,
                UpdatePerspectiveInput {
                    icon: Some(Some("⭐".to_string())),
                    ..Default::default()
                },
            ),
        ),
        (
            "replace rules",
            update(
                &mut storage,
                UpdatePerspectiveInput {
                    filter_rules_json: Some(rules_json("v2")),
                    ..Default::default()
                },
            ),
        ),
        (
            "group",
            update(
                &mut storage,
                UpdatePerspectiveInput {
                    group_by: Some(Some("project".to_string())),
                    ..Default::default()
                },
            ),
        ),
        (
            "sort",
            update(
                &mut storage,
                UpdatePerspectiveInput {
                    sort_by: Some(Some("defer".to_string())),
                    sort_order: Some(SortOrder::Desc),
                    ..Default::default()
                },
            ),
        ),
        (
            "reorder",
            storage
                .reorder_perspective(p.id, None, Some(neighbor.id))
                .unwrap(),
        ),
        ("move down", storage.move_perspective_down(p.id).unwrap()),
        ("move up", storage.move_perspective_up(p.id).unwrap()),
        (
            "soft delete",
            storage.soft_delete_perspective(p.id).unwrap(),
        ),
    ];

    for pair in steps.windows(2) {
        let (before, after) = (&pair[0], &pair[1]);
        assert!(
            after.1.modified_at > before.1.modified_at,
            "'{}' must advance modified_at past '{}' ({} vs {})",
            after.0,
            before.0,
            after.1.modified_at.as_str(),
            before.1.modified_at.as_str()
        );
    }
    let last = &steps.last().unwrap().1;
    assert_eq!(raw_timestamps(&storage, p.id).0, last.modified_at.as_str());
    assert_eq!(
        storage.get_perspective(neighbor.id).unwrap(),
        Some(neighbor),
        "moving one perspective must not rewrite its neighbor"
    );
}

// ===========================================================================
// Whole-workspace task query
// ===========================================================================

fn add_task(
    storage: &mut Storage,
    title: &str,
    customize: impl FnOnce(&mut CreateTaskInput),
) -> Uuid {
    let mut input = CreateTaskInput {
        title: title.to_string(),
        ..Default::default()
    };
    customize(&mut input);
    storage.create_task(input).expect("create task").id
}

fn add_project(
    storage: &mut Storage,
    title: &str,
    customize: impl FnOnce(&mut CreateProjectInput),
) -> Uuid {
    let mut input = CreateProjectInput {
        title: title.to_string(),
        ..Default::default()
    };
    customize(&mut input);
    storage.create_project(input).expect("create project").id
}

fn set_project_status(storage: &mut Storage, project_id: Uuid, status: ProjectStatus) {
    storage
        .update_project(
            project_id,
            UpdateProjectInput {
                status: Some(status),
                ..Default::default()
            },
        )
        .expect("update project status");
}

#[test]
fn workspace_task_query_matches_per_view_queries_for_every_state() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);

    let errand = storage
        .create_tag(CreateTagInput {
            title: "外出".to_string(),
            ..Default::default()
        })
        .unwrap();
    let waiting = storage
        .create_tag(CreateTagInput {
            title: "等待".to_string(),
            status: TagStatus::OnHold,
            ..Default::default()
        })
        .unwrap();

    // Inbox.
    let inbox_ready = add_task(&mut storage, "回电话", |t| t.tag_ids = vec![errand.id]);
    let inbox_due = add_task(&mut storage, "交水费", |t| {
        t.flagged = true;
        t.due_at = Some(normalize_due_at("2026-12-04T18:00").unwrap());
    });
    let inbox_deferred = add_task(&mut storage, "下周再看", |t| {
        t.defer_at = Some(normalize_defer_at("2026-12-10").unwrap());
    });
    let inbox_waiting = add_task(&mut storage, "等报价", |t| {
        t.tag_ids = vec![waiting.id, errand.id];
    });
    let inbox_done = add_task(&mut storage, "已寄快递", |_| {});
    let inbox_dropped = add_task(&mut storage, "取消的预约", |_| {});
    let inbox_deleted = add_task(&mut storage, "误建任务", |_| {});

    // Sequential project: the first step is done, the second is next, the third waits.
    let seq = add_project(&mut storage, "搬家", |p| {
        p.project_type = ProjectType::Sequential;
    });
    let s1 = add_task(&mut storage, "订搬家公司", |t| {
        t.project_id = Some(seq)
    });
    let s2 = add_task(&mut storage, "打包书籍", |t| t.project_id = Some(seq));
    let s3 = add_task(&mut storage, "退还钥匙", |t| t.project_id = Some(seq));

    // Flagged parallel project with a due date, a sequential action group, and a closed parent.
    let par = add_project(&mut storage, "装修", |p| {
        p.flagged = true;
        p.due_at = Some(normalize_due_at("2026-12-31").unwrap());
    });
    let group = add_task(&mut storage, "选购灯具", |t| {
        t.project_id = Some(par);
        t.order_mode = OrderMode::Sequential;
    });
    let g1 = add_task(&mut storage, "量尺寸", |t| {
        t.parent_task_id = Some(group)
    });
    let g2 = add_task(&mut storage, "下单", |t| t.parent_task_id = Some(group));
    let closed_parent = add_task(&mut storage, "刷墙", |t| t.project_id = Some(par));
    let orphaned_child = add_task(&mut storage, "买滚筒", |t| {
        t.parent_task_id = Some(closed_parent);
    });
    let par_loose = add_task(&mut storage, "联系物业", |t| t.project_id = Some(par));

    // Project deferred into the future: its tasks inherit the defer date.
    let later = add_project(&mut storage, "年度体检", |p| {
        p.defer_at = Some(normalize_defer_at("2026-12-20").unwrap());
    });
    let later_task = add_task(&mut storage, "预约体检", |t| t.project_id = Some(later));

    // On-hold, completed, dropped, and deleted projects, each with a task left open.
    let hold = add_project(&mut storage, "学吉他", |_| {});
    let hold_task = add_task(&mut storage, "买琴弦", |t| t.project_id = Some(hold));
    let done = add_project(&mut storage, "旧项目", |_| {});
    let done_task = add_task(&mut storage, "收尾文档", |t| t.project_id = Some(done));
    let dropped = add_project(&mut storage, "放弃的计划", |_| {});
    let dropped_task = add_task(&mut storage, "调研", |t| t.project_id = Some(dropped));
    let gone = add_project(&mut storage, "已删除项目", |_| {});
    let gone_task = add_task(&mut storage, "看不见", |t| t.project_id = Some(gone));

    for (id, status) in [
        (inbox_done, TaskLifecycleStatus::Completed),
        (inbox_dropped, TaskLifecycleStatus::Dropped),
        (s1, TaskLifecycleStatus::Completed),
        (closed_parent, TaskLifecycleStatus::Completed),
    ] {
        storage.set_task_status_at(id, status, now).unwrap();
    }
    storage.soft_delete_task(inbox_deleted).unwrap();
    set_project_status(&mut storage, hold, ProjectStatus::OnHold);
    set_project_status(&mut storage, done, ProjectStatus::Completed);
    set_project_status(&mut storage, dropped, ProjectStatus::Dropped);
    storage.soft_delete_project(gone).unwrap();

    let workspace = storage.list_workspace_tasks_at(now).unwrap();
    let by_id: HashMap<Uuid, &TaskItemView> = workspace.iter().map(|v| (v.task.id, v)).collect();
    assert_eq!(
        by_id.len(),
        workspace.len(),
        "each task appears exactly once"
    );
    assert!(
        !by_id.contains_key(&inbox_deleted),
        "deleted tasks are excluded"
    );
    assert!(
        !by_id.contains_key(&gone_task),
        "tasks of deleted projects are excluded"
    );

    // 1. The container views under `All` cover exactly the same tasks, hydrated identically.
    let mut per_container = storage
        .list_inbox_tasks_filtered(TaskViewFilter::All, now)
        .unwrap();
    for project in [seq, par, later, hold, done, dropped] {
        per_container.extend(
            storage
                .list_project_tasks_filtered(project, TaskViewFilter::All, now)
                .unwrap(),
        );
    }
    let container_ids: BTreeSet<Uuid> = per_container.iter().map(|v| v.task.id).collect();
    let workspace_ids: BTreeSet<Uuid> = by_id.keys().copied().collect();
    assert_eq!(container_ids, workspace_ids);
    assert_eq!(per_container.len(), workspace.len());
    for view in &per_container {
        assert_eq!(
            by_id.get(&view.task.id).copied(),
            Some(view),
            "task '{}' differs from its container view",
            view.task.title
        );
    }

    // 2. Cross-container views and single-task detail agree as well.
    let cross_views = storage
        .list_tag_tasks_filtered(errand.id, TaskViewFilter::All, now)
        .unwrap()
        .into_iter()
        .chain(
            storage
                .list_tag_tasks_filtered(waiting.id, TaskViewFilter::All, now)
                .unwrap(),
        )
        .chain(
            storage
                .list_flagged_tasks_filtered(TaskViewFilter::All, now)
                .unwrap(),
        );
    for view in cross_views {
        assert_eq!(
            by_id.get(&view.task.id).copied(),
            Some(&view),
            "task '{}' differs from its tag/flagged view",
            view.task.title
        );
    }
    for view in &workspace {
        assert_eq!(
            storage
                .get_task_detail_at(view.task.id, now)
                .unwrap()
                .as_ref(),
            Some(view),
            "task '{}' differs from its detail view",
            view.task.title
        );
    }

    // 3. The fixture really exercises every availability state and block reason.
    use BlockReason::{
        AncestorClosed, Deferred, HasIncompleteSubtasks, ProjectClosed, ProjectOnHold,
        SequentialOrder, TagOnHold,
    };
    use TaskAvailability::{Available, Blocked, Completed, Dropped};
    let expected = [
        (inbox_ready, Available, None, true),
        (inbox_due, Available, None, true),
        (inbox_deferred, Blocked, Some(Deferred), false),
        (inbox_waiting, Blocked, Some(TagOnHold), false),
        (inbox_done, Completed, None, false),
        (inbox_dropped, Dropped, None, false),
        (s1, Completed, None, false),
        (s2, Available, None, true),
        (s3, Blocked, Some(SequentialOrder), false),
        (group, Blocked, Some(HasIncompleteSubtasks), false),
        (g1, Available, None, true),
        (g2, Blocked, Some(SequentialOrder), false),
        (closed_parent, Completed, None, false),
        (orphaned_child, Blocked, Some(AncestorClosed), false),
        // Available, but only the first available task of a parallel project is its next action.
        (par_loose, Available, None, false),
        (later_task, Blocked, Some(Deferred), false),
        (hold_task, Blocked, Some(ProjectOnHold), false),
        (done_task, Blocked, Some(ProjectClosed), false),
        (dropped_task, Blocked, Some(ProjectClosed), false),
    ];
    assert_eq!(workspace.len(), expected.len());
    for (id, availability, block_reason, is_next) in expected {
        let view = by_id[&id];
        assert_eq!(
            (view.availability, view.block_reason, view.is_next_action),
            (availability, block_reason, is_next),
            "task '{}'",
            view.task.title
        );
    }

    // Inherited attributes, tags, hierarchy, and project info are populated too.
    let g1_view = by_id[&g1];
    assert!(g1_view.effective.effective_flagged);
    assert_eq!(
        g1_view.effective.effective_due_at,
        Some(normalize_due_at("2026-12-31").unwrap())
    );
    assert_eq!(g1_view.project_title.as_deref(), Some("装修"));
    assert_eq!(g1_view.project_type, Some(ProjectType::Parallel));
    assert_eq!(g1_view.project_status, Some(ProjectStatus::Active));
    assert_eq!(g1_view.depth, 1);
    assert_eq!(by_id[&group].subtask_count, 2);
    assert_eq!(
        by_id[&later_task].effective.effective_defer_at,
        Some(normalize_defer_at("2026-12-20").unwrap())
    );
    assert_eq!(
        by_id[&done_task].project_status,
        Some(ProjectStatus::Completed)
    );
    assert!(by_id[&orphaned_child].has_closed_ancestor);
    let waiting_tags: Vec<&str> = by_id[&inbox_waiting]
        .tags
        .iter()
        .map(|t| t.title.as_str())
        .collect();
    assert_eq!(waiting_tags, vec!["等待", "外出"]);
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
fn workspace_task_query_hydrates_5000_tasks_without_per_task_queries() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = dt(2026, 12, 4, 10, 0);
    let created = UtcTimestamp::parse("2026-12-01T00:00:00.000Z").unwrap();
    let tag = storage
        .create_tag(CreateTagInput {
            title: "批量".to_string(),
            ..Default::default()
        })
        .unwrap();
    let projects: Vec<Uuid> = (0..8)
        .map(|i| {
            add_project(&mut storage, &format!("批量项目 {i}"), |p| {
                if i % 2 == 0 {
                    p.project_type = ProjectType::Sequential;
                }
            })
        })
        .collect();

    // Bulk-insert 5,000 tasks (every 9th in the Inbox, every 5th completed, every 3rd tagged).
    {
        let tx = storage.connection_mut().transaction().unwrap();
        {
            let mut insert_task = tx
                .prepare(
                    "INSERT INTO tasks (id, title, project_id, sort_key, completed_at,
                                        created_at, modified_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                )
                .unwrap();
            let mut insert_link = tx
                .prepare(
                    "INSERT INTO task_tags (id, task_id, tag_id, sort_key, created_at, modified_at)
                     VALUES (?1, ?2, ?3, 'a0', ?4, ?4)",
                )
                .unwrap();
            let keys = generate_n_sort_keys_between(None, None, 5_000).unwrap();
            for (i, key) in keys.iter().enumerate() {
                let task_id = Uuid::new_v4();
                let project = (i % 9 != 0).then(|| projects[i % projects.len()].to_string());
                let completed_at = (i % 5 == 0).then_some(created.as_str());
                insert_task
                    .execute((
                        task_id.to_string(),
                        format!("批量任务 {i}"),
                        project.as_deref(),
                        key,
                        completed_at,
                        created.as_str(),
                    ))
                    .unwrap();
                if i % 3 == 0 {
                    insert_link
                        .execute((
                            Uuid::new_v4().to_string(),
                            task_id.to_string(),
                            tag.id.to_string(),
                            created.as_str(),
                        ))
                        .unwrap();
                }
            }
        }
        tx.commit().unwrap();
    }

    let statements = AtomicUsize::new(0);
    unsafe {
        ffi::sqlite3_trace_v2(
            storage.connection().handle(),
            ffi::SQLITE_TRACE_STMT,
            Some(count_sqlite_stmt_callback),
            (&statements as *const AtomicUsize)
                .cast_mut()
                .cast::<c_void>(),
        );
    }
    let workspace = storage.list_workspace_tasks_at(now).unwrap();
    unsafe {
        ffi::sqlite3_trace_v2(storage.connection().handle(), 0, None, std::ptr::null_mut());
    }

    assert_eq!(workspace.len(), 5_000);
    assert_eq!(
        workspace
            .iter()
            .filter(|v| v.availability == TaskAvailability::Completed)
            .count(),
        1_000,
        "completed tasks are part of the perspective candidate set"
    );
    assert_eq!(
        workspace.iter().filter(|v| !v.tags.is_empty()).count(),
        1_667
    );
    assert_eq!(
        workspace
            .iter()
            .filter(|v| v.task.project_id.is_none())
            .count(),
        556
    );
    let executed = statements.load(Ordering::Relaxed);
    assert!(
        executed < 50,
        "5,000 tasks must hydrate with a handful of batched queries, saw {executed} statements"
    );
}

// ===========================================================================
// JSON export / import
// ===========================================================================

#[test]
fn perspectives_survive_json_export_and_import_into_an_empty_database() {
    let mut source = Storage::open_in_memory().unwrap();
    let today = source
        .create_perspective(CreatePerspectiveInput {
            title: "今天可做".to_string(),
            icon: Some("☀".to_string()),
            filter_rules_json: TODAY_RULES.to_string(),
            group_by: Some("project".to_string()),
            sort_by: Some("due".to_string()),
            sort_order: SortOrder::Desc,
            position: InsertPosition::Back,
        })
        .unwrap();
    let flagged = new_perspective(&mut source, "旗标");
    source
        .update_perspective(
            flagged.id,
            UpdatePerspectiveInput {
                group_by: Some(Some("tag".to_string())),
                ..Default::default()
            },
        )
        .unwrap();
    let flagged = source.move_perspective_up(flagged.id).unwrap();
    let retired = new_perspective(&mut source, "停用");
    source.soft_delete_perspective(retired.id).unwrap();

    let json = source.export_json().unwrap();
    let mut target = Storage::open_in_memory().unwrap();
    let report = target.import_json(&json).unwrap();
    assert_eq!(
        report.perspectives.inserted, 3,
        "tombstones are carried over"
    );
    assert_eq!(report.perspectives.updated, 0);

    assert_eq!(
        target.get_perspective(today.id).unwrap(),
        Some(today.clone())
    );
    assert_eq!(
        target.get_perspective(flagged.id).unwrap(),
        Some(flagged.clone())
    );
    assert_eq!(target.get_perspective(retired.id).unwrap(), None);
    assert_eq!(
        target.list_perspectives().unwrap(),
        vec![flagged.clone(), today.clone()]
    );
    assert_eq!(
        target.export_document().unwrap().perspectives,
        source.export_document().unwrap().perspectives
    );

    // Imported perspectives stay fully editable through the repository API.
    let renamed = target
        .update_perspective(
            today.id,
            UpdatePerspectiveInput {
                title: Some("今日".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(renamed.modified_at > today.modified_at);
    target.move_perspective_up(today.id).unwrap();
    assert_eq!(listed_ids(&target), vec![today.id, flagged.id]);

    // Re-importing the older snapshot leaves the newer local edit in place.
    let again = target.import_json(&json).unwrap();
    assert_eq!(again.perspectives.inserted, 0);
    assert_eq!(again.perspectives.updated, 0);
    assert_eq!(
        target.get_perspective(today.id).unwrap().map(|p| p.title),
        Some("今日".to_string())
    );
}
