//! Integration tests for daily rotating backups (`F-72`).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::NaiveDate;
use fovea_core::{
    CoreError, CreateTaskInput, DAILY_BACKUP_RETENTION, Storage, daily_backup_file_name,
    list_daily_backups,
};
use uuid::Uuid;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("fovea-{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).expect("create isolated test temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn date(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

fn add_task(storage: &mut Storage, title: &str) {
    storage
        .create_task(CreateTaskInput {
            title: title.to_string(),
            ..CreateTaskInput::default()
        })
        .expect("create task");
}

fn task_titles(db_path: &Path) -> Vec<String> {
    let storage = Storage::open(db_path).expect("snapshot must open as a normal Fovea database");
    let mut titles: Vec<String> = storage
        .list_inbox_tasks(true)
        .expect("list snapshot tasks")
        .into_iter()
        .map(|item| item.task.title)
        .collect();
    titles.sort();
    titles
}

fn file_names(dir: &Path) -> BTreeSet<String> {
    fs::read_dir(dir)
        .expect("read backup dir")
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

/// Creates a placeholder daily snapshot so retention can be exercised without real databases.
fn seed_daily_file(dir: &Path, day: NaiveDate) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(daily_backup_file_name(day));
    fs::write(&path, format!("placeholder {day}")).unwrap();
    path
}

#[test]
fn first_backup_of_the_day_is_a_complete_openable_snapshot() {
    let tmp = TempDirGuard::new("backup-first");
    let db_path = tmp.path().join("fovea.db");
    let backup_dir = tmp.path().join("backups");
    let today = date(2026, 12, 4);

    let mut storage = Storage::open(&db_path).unwrap();
    add_task(&mut storage, "写周报");
    add_task(&mut storage, "买牛奶");

    // The live database is in WAL mode with uncheckpointed writes; the snapshot must still be
    // complete and the missing backup directory must be created.
    let report = storage
        .run_daily_backup(&backup_dir, today, DAILY_BACKUP_RETENTION)
        .expect("daily backup should succeed");

    assert!(report.created);
    assert_eq!(report.date, today);
    assert_eq!(report.path, backup_dir.join("fovea-2026-12-04.db"));
    assert!(report.pruned.is_empty());
    assert!(report.prune_failed.is_empty());
    assert_eq!(
        file_names(&backup_dir),
        BTreeSet::from(["fovea-2026-12-04.db".to_string()]),
        "no temporary files may be left behind"
    );
    assert_eq!(task_titles(&report.path), vec!["买牛奶", "写周报"]);
}

#[test]
fn a_day_that_already_has_a_snapshot_is_left_untouched() {
    let tmp = TempDirGuard::new("backup-same-day");
    let backup_dir = tmp.path().join("backups");
    let today = date(2026, 12, 4);

    let mut storage = Storage::open(tmp.path().join("fovea.db")).unwrap();
    add_task(&mut storage, "早上的任务");
    let first = storage
        .run_daily_backup(&backup_dir, today, DAILY_BACKUP_RETENTION)
        .unwrap();
    assert!(first.created);
    let bytes_before = fs::read(&first.path).unwrap();

    add_task(&mut storage, "下午的任务");
    let second = storage
        .run_daily_backup(&backup_dir, today, DAILY_BACKUP_RETENTION)
        .unwrap();

    assert!(!second.created, "one snapshot per calendar day");
    assert_eq!(second.path, first.path);
    assert_eq!(fs::read(&second.path).unwrap(), bytes_before);
    assert_eq!(task_titles(&second.path), vec!["早上的任务"]);

    // The next calendar day gets its own snapshot with the newer data.
    let tomorrow = storage
        .run_daily_backup(&backup_dir, date(2026, 12, 5), DAILY_BACKUP_RETENTION)
        .unwrap();
    assert!(tomorrow.created);
    assert_eq!(
        task_titles(&tomorrow.path),
        vec!["下午的任务", "早上的任务"]
    );
    assert_eq!(task_titles(&first.path), vec!["早上的任务"]);
}

#[test]
fn retention_keeps_the_newest_seven_and_only_deletes_daily_snapshots() {
    let tmp = TempDirGuard::new("backup-retention");
    let backup_dir = tmp.path().join("backups");
    let today = date(2026, 12, 10);

    // Nine earlier days, including a gap and a month boundary.
    let older_days = [
        date(2026, 11, 28),
        date(2026, 11, 29),
        date(2026, 11, 30),
        date(2026, 12, 1),
        date(2026, 12, 2),
        date(2026, 12, 3),
        date(2026, 12, 5),
        date(2026, 12, 8),
        date(2026, 12, 9),
    ];
    for day in older_days {
        seed_daily_file(&backup_dir, day);
    }

    // Things that merely live next to the snapshots must survive pruning.
    let bystanders = [
        "fovea.db",
        "notes.txt",
        "fovea-2020-01-01.db.bak",
        "fovea-2020-1-1.db",
        "fovea-pre-import-2020-01-01.db",
        "FOVEA-2020-01-02.DB.keep",
    ];
    for name in bystanders {
        fs::write(backup_dir.join(name), "keep me").unwrap();
    }
    // A directory that happens to carry a daily snapshot name is not a snapshot.
    fs::create_dir_all(backup_dir.join("fovea-2019-01-01.db")).unwrap();

    let storage = Storage::open_in_memory().unwrap();
    let report = storage
        .run_daily_backup(&backup_dir, today, DAILY_BACKUP_RETENTION)
        .unwrap();

    assert!(report.created);
    let mut pruned: Vec<String> = report
        .pruned
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    pruned.sort();
    assert_eq!(
        pruned,
        vec![
            "fovea-2026-11-28.db",
            "fovea-2026-11-29.db",
            "fovea-2026-11-30.db"
        ]
    );
    assert!(report.prune_failed.is_empty());

    let kept: Vec<NaiveDate> = list_daily_backups(&backup_dir)
        .unwrap()
        .into_iter()
        .map(|b| b.date)
        .collect();
    assert_eq!(
        kept,
        vec![
            date(2026, 12, 10),
            date(2026, 12, 9),
            date(2026, 12, 8),
            date(2026, 12, 5),
            date(2026, 12, 3),
            date(2026, 12, 2),
            date(2026, 12, 1),
        ],
        "exactly seven snapshots remain, newest first"
    );

    let names = file_names(&backup_dir);
    for name in bystanders {
        assert!(names.contains(name), "{name} must not be deleted");
        assert_eq!(
            fs::read_to_string(backup_dir.join(name)).unwrap(),
            "keep me"
        );
    }
    assert!(backup_dir.join("fovea-2019-01-01.db").is_dir());

    // Running again on the same day is a no-op.
    let again = storage
        .run_daily_backup(&backup_dir, today, DAILY_BACKUP_RETENTION)
        .unwrap();
    assert!(!again.created);
    assert!(again.pruned.is_empty());
    assert_eq!(list_daily_backups(&backup_dir).unwrap().len(), 7);
}

#[test]
fn todays_snapshot_survives_even_when_the_clock_moved_backwards() {
    let tmp = TempDirGuard::new("backup-clock-skew");
    let backup_dir = tmp.path().join("backups");

    // Seven snapshots dated after "today".
    let future_days: Vec<NaiveDate> = (10..=16).map(|d| date(2026, 12, d)).collect();
    for day in &future_days {
        seed_daily_file(&backup_dir, *day);
    }
    let today = date(2026, 12, 4);

    let storage = Storage::open_in_memory().unwrap();
    let report = storage
        .run_daily_backup(&backup_dir, today, DAILY_BACKUP_RETENTION)
        .unwrap();

    assert!(report.created);
    assert!(report.path.is_file(), "today's snapshot must be kept");
    assert_eq!(
        report.pruned,
        vec![backup_dir.join("fovea-2026-12-10.db")],
        "the oldest of the other snapshots makes room"
    );
    assert_eq!(list_daily_backups(&backup_dir).unwrap().len(), 7);
}

#[test]
fn retention_of_one_keeps_only_today_and_zero_is_rejected() {
    let tmp = TempDirGuard::new("backup-retention-bounds");
    let backup_dir = tmp.path().join("backups");
    seed_daily_file(&backup_dir, date(2026, 12, 2));
    seed_daily_file(&backup_dir, date(2026, 12, 3));
    let today = date(2026, 12, 4);

    let storage = Storage::open_in_memory().unwrap();

    let err = storage
        .run_daily_backup(&backup_dir, today, 0)
        .expect_err("retention 0 would delete every snapshot");
    assert!(matches!(err, CoreError::Validation(_)), "{err:?}");
    assert_eq!(
        list_daily_backups(&backup_dir).unwrap().len(),
        2,
        "a rejected call must not touch the directory"
    );

    let report = storage.run_daily_backup(&backup_dir, today, 1).unwrap();
    assert!(report.created);
    assert_eq!(report.pruned.len(), 2);
    let remaining = list_daily_backups(&backup_dir).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].date, today);
    assert_eq!(remaining[0].path, report.path);
}

#[test]
fn an_occupied_snapshot_path_fails_without_deleting_anything() {
    let tmp = TempDirGuard::new("backup-occupied");
    let backup_dir = tmp.path().join("backups");
    let today = date(2026, 12, 20);
    for d in 1..=9 {
        seed_daily_file(&backup_dir, date(2026, 12, d));
    }
    // A directory sits where today's snapshot file should go.
    fs::create_dir_all(backup_dir.join(daily_backup_file_name(today))).unwrap();

    let storage = Storage::open_in_memory().unwrap();
    let err = storage
        .run_daily_backup(&backup_dir, today, DAILY_BACKUP_RETENTION)
        .expect_err("cannot write a snapshot over a directory");
    assert!(matches!(err, CoreError::Storage(_)), "{err:?}");
    assert_eq!(
        list_daily_backups(&backup_dir).unwrap().len(),
        9,
        "older snapshots are only pruned once today's snapshot exists"
    );
}

#[test]
fn listing_handles_a_missing_directory_and_sorts_newest_first() {
    let tmp = TempDirGuard::new("backup-list");
    let backup_dir = tmp.path().join("does-not-exist-yet");
    assert!(list_daily_backups(&backup_dir).unwrap().is_empty());

    seed_daily_file(&backup_dir, date(2026, 1, 31));
    seed_daily_file(&backup_dir, date(2025, 12, 31));
    seed_daily_file(&backup_dir, date(2026, 2, 1));

    let listed = list_daily_backups(&backup_dir).unwrap();
    assert_eq!(
        listed.iter().map(|b| b.date).collect::<Vec<_>>(),
        vec![date(2026, 2, 1), date(2026, 1, 31), date(2025, 12, 31)]
    );
    assert_eq!(listed[0].path, backup_dir.join("fovea-2026-02-01.db"));
}
