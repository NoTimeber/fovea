//! Pure Rust + CPUI immediate-mode desktop interface layer for Fovea.
//!
//! `fovea-app` owns the Simplified Chinese 3-pane GTD layout (navigation sidebar,
//! central task stage with native IME quick-capture input, and right-hand inspector),
//! desktop keyboard shortcuts, and platform-appropriate SQLite database path resolution.
//! Core domain rules and SQLite WAL persistence are invoked directly in-process from
//! `fovea-core` with zero IPC overhead.

pub mod app;
pub mod error;
pub mod paths;
pub mod views;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use cpui::{Appearance, BaseColor, Color, Locale, Options, Theme};
use fovea_core::{CoreError, Storage};
use uuid::Uuid;

pub use app::FoveaApp;
pub use error::{AppError, AppResult};
pub use paths::{
    DATABASE_FILENAME, LEGACY_DATA_DIR_NAME, default_data_dir, default_database_path,
    default_legacy_database_path, legacy_database_path_from,
};
pub use views::{AppCommand, BuiltInView, default_keymap};

/// Default logical window dimensions `(width, height)` for the Fovea desktop shell.
pub const DEFAULT_WINDOW_SIZE: (f32, f32) = (1120.0, 740.0);

/// Minimum logical window dimensions `(width, height)` preserving usable 3-pane geometry.
pub const MIN_WINDOW_SIZE: (f32, f32) = (840.0, 560.0);

/// Builds the default [`cpui::Options`] for Fovea's main desktop window.
pub fn window_options() -> Options {
    let light = Theme::light()
        .with_base_color(BaseColor::Slate)
        .with_accent(Color::hex(0x0284c7));
    let dark = Theme::dark()
        .with_base_color(BaseColor::Slate)
        .with_accent(Color::hex(0x38bdf8));

    Options::new("Fovea")
        .size(DEFAULT_WINDOW_SIZE.0, DEFAULT_WINDOW_SIZE.1)
        .min_size(MIN_WINDOW_SIZE.0, MIN_WINDOW_SIZE.1)
        .appearance(Appearance::System)
        .themes(light, dark)
        .keymap(default_keymap())
        .locale(Locale::zh_cn())
}

/// Strictly probes whether `path` refers to an existing regular file.
///
/// Unlike [`Path::exists`] / [`Path::is_file`], which collapse permission denials and other I/O
/// errors into `false`, this helper only returns `Ok(false)` when [`std::fs::metadata`] reports
/// [`io::ErrorKind::NotFound`]. Directories, non-regular entries, permission errors, and other
/// metadata failures are returned as explicit [`AppError`]s so startup never creates an empty
/// database that shadows inaccessible legacy data.
pub(crate) fn probe_regular_file(path: &Path) -> AppResult<bool> {
    classify_metadata_result(path, fs::metadata(path))
}

fn classify_metadata_result(path: &Path, result: io::Result<fs::Metadata>) -> AppResult<bool> {
    match result {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(AppError::InvalidDatabasePath {
            path: path.to_path_buf(),
            reason: "目标路径已被目录或非普通文件占用".to_string(),
        }),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(AppError::DatabaseIo {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn sqlite_sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn staged_migration_path(target_path: &Path) -> AppResult<PathBuf> {
    let file_name = target_path
        .file_name()
        .ok_or_else(|| AppError::InvalidDatabasePath {
            path: target_path.to_path_buf(),
            reason: "数据库目标路径缺少文件名".to_string(),
        })?;

    let mut staged_name = file_name.to_os_string();
    staged_name.push(format!(
        ".migrate-{}-{}.tmp",
        std::process::id(),
        Uuid::new_v4().simple()
    ));

    Ok(match target_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(staged_name),
        _ => PathBuf::from(staged_name),
    })
}

/// Best-effort RAII guard that removes the staged migration snapshot and any `-wal` / `-shm`
/// sidecars when exiting the migration routine (on both success and error paths).
struct StagedDbCleanup {
    path: PathBuf,
}

impl StagedDbCleanup {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for StagedDbCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_file(sqlite_sidecar_path(&self.path, "-wal"));
        let _ = fs::remove_file(sqlite_sidecar_path(&self.path, "-shm"));
    }
}

/// Automatically migrates a legacy Tauri (`app.fovea.desktop/fovea.db`) SQLite database to
/// `new_path` when `new_path` does not yet exist and `legacy_path` is an existing regular file.
///
/// 1. Strictly probes both `new_path` and `legacy_path` via [`probe_regular_file`] so permission
///    or directory conflicts are never silently treated as missing files.
/// 2. Opens `legacy_path` via [`Storage::open`] (replaying any uncheckpointed `.db-wal` frames),
///    writes an isolated staged snapshot (`<filename>.migrate-<pid>-<uuid>.tmp`) in `new_path`'s
///    parent directory via [`Storage::backup_to`], and drops `legacy_storage`.
/// 3. Validates the staged snapshot via [`Storage::open`], [`Storage::get_workspace_counts`],
///    [`Storage::journal_mode`], and a `TRUNCATE` WAL checkpoint BEFORE publishing, cleaning up
///    the staged file and sidecars on failure without touching `new_path`.
/// 4. Publishes atomically without overwriting using [`std::fs::hard_link`]: if a concurrent
///    process already published `new_path` (`AlreadyExists`), this call leaves `new_path` intact,
///    cleans up its staged snapshot, and returns `Ok(false)`.
///
/// Legacy files are left untouched as a safety fallback. Returns `Ok(true)` if this call
/// published the migrated database, or `Ok(false)` if `new_path` already existed or no legacy
/// database was present.
pub fn migrate_legacy_database_if_needed(new_path: &Path, legacy_path: &Path) -> AppResult<bool> {
    migrate_legacy_database_with_hook(new_path, legacy_path, |_| {})
}

fn migrate_legacy_database_with_hook<F>(
    new_path: &Path,
    legacy_path: &Path,
    before_publish: F,
) -> AppResult<bool>
where
    F: FnOnce(&Path),
{
    if probe_regular_file(new_path)? {
        return Ok(false);
    }
    if !probe_regular_file(legacy_path)? {
        return Ok(false);
    }

    let staged_path = staged_migration_path(new_path)?;
    // Declared BEFORE any handle to `staged_path` so Rust's reverse drop order guarantees all
    // SQLite handles on `staged_path` close before cleanup removes the file and `-wal`/`-shm`.
    let _staged_cleanup = StagedDbCleanup::new(staged_path.clone());

    {
        let legacy_storage = Storage::open(legacy_path)?;
        legacy_storage.backup_to(&staged_path)?;
        drop(legacy_storage);
    }

    // Validate startup queries on the staged snapshot BEFORE publishing to `new_path`, and
    // flush any WAL frames back into the single staged file so `hard_link` publishes all data.
    {
        let staged_storage = Storage::open(&staged_path)?;
        let _ = staged_storage.get_workspace_counts()?;
        let _ = staged_storage.journal_mode()?;
        let (busy, _, _): (i64, i64, i64) = staged_storage
            .connection()
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(CoreError::from)?;
        if busy != 0 {
            return Err(AppError::Core(CoreError::Storage(format!(
                "暂存迁移库未能完成 WAL 检查点：{}",
                staged_path.display()
            ))));
        }
        drop(staged_storage);
    }

    before_publish(&staged_path);

    // Non-replacing atomic publish (winner-takes-all): never overwrite an existing `new_path`
    // created by a concurrent process.
    match fs::hard_link(&staged_path, new_path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let _ = probe_regular_file(new_path)?;
            Ok(false)
        }
        Err(source) => Err(AppError::DatabaseIo {
            path: new_path.to_path_buf(),
            source,
        }),
    }
}

/// Opens [`FoveaApp`] against `new_path`, first migrating from `legacy_path` if `new_path` does
/// not yet exist and `legacy_path` is present.
pub fn open_app_with_migration(new_path: &Path, legacy_path: &Path) -> AppResult<FoveaApp> {
    let _ = migrate_legacy_database_if_needed(new_path, legacy_path)?;
    FoveaApp::open(new_path)
}

/// Pure-path helper that resolves both current and legacy database paths under an injectable
/// `data_root` directory for `target_os`, performs legacy migration when needed, and opens
/// [`FoveaApp`].
pub fn open_app_for_data_root(data_root: &Path, target_os: &str) -> AppResult<FoveaApp> {
    let new_path = data_root
        .join(paths::app_data_dir_name(target_os))
        .join(DATABASE_FILENAME);
    let legacy_path = legacy_database_path_from(data_root);
    open_app_with_migration(&new_path, &legacy_path)
}

/// Resolves the platform local database path (migrating a legacy `app.fovea.desktop/fovea.db`
/// database if present), opens SQLite WAL storage, and launches Fovea's native CPUI window until
/// closed.
pub fn run() -> AppResult<()> {
    let (db_path, legacy_path) = paths::default_database_paths()?;
    let app = open_app_with_migration(&db_path, &legacy_path)?;
    cpui::run(window_options(), app)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Barrier};
    use std::thread;

    use fovea_core::{SCHEMA_VERSION, Storage};
    use uuid::Uuid;

    use super::{
        AppError, DATABASE_FILENAME, FoveaApp, classify_metadata_result, legacy_database_path_from,
        migrate_legacy_database_if_needed, migrate_legacy_database_with_hook,
        open_app_for_data_root, open_app_with_migration, probe_regular_file, sqlite_sidecar_path,
    };

    fn unique_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fovea-app-{tag}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create isolated test temp dir");
        dir
    }

    fn wal_sidecar_path(db_path: &Path) -> PathBuf {
        sqlite_sidecar_path(db_path, "-wal")
    }

    fn insert_inbox_task(storage: &Storage, id: &str, title: &str, sort_key: &str, now: &str) {
        storage
            .connection()
            .execute(
                "INSERT INTO tasks (
                    id, title, project_id, order_mode, sort_key, flagged, created_at, modified_at
                 ) VALUES (?1, ?2, NULL, 'parallel', ?3, 0, ?4, ?4)",
                [id, title, sort_key, now],
            )
            .expect("insert inbox task");
    }

    fn assert_no_staged_temp_files(dir: &Path) {
        if !dir.exists() {
            return;
        }
        let leftover: Vec<String> = fs::read_dir(dir)
            .expect("read target DB parent dir")
            .filter_map(|entry| {
                let name = entry.ok()?.file_name().to_string_lossy().into_owned();
                (name.contains(".migrate-")
                    || name.contains(".fovea-bak-")
                    || name.ends_with(".tmp"))
                .then_some(name)
            })
            .collect();
        assert!(
            leftover.is_empty(),
            "expected zero leftover staged migration files in '{}', found: {leftover:?}",
            dir.display()
        );
    }

    #[test]
    fn migrates_legacy_database_with_uncheckpointed_wal_and_preserves_legacy_files() {
        let root = unique_test_dir("legacy-wal-migration");
        let staging_dir = root.join("staging");
        let staging_db = staging_dir.join(DATABASE_FILENAME);

        // 1. Seed a legacy WAL database with autocheckpoint disabled so committed records remain
        //    only inside the `-wal` sidecar rather than flushed into the main `.db` file.
        let mut staging_storage = Storage::open(&staging_db).expect("open staging legacy DB");
        let now = "2026-12-03T10:00:00.000Z";
        let project_id = Uuid::new_v4().to_string();
        let inbox_task_id = Uuid::new_v4().to_string();
        let project_task_id = Uuid::new_v4().to_string();
        let deleted_task_id = Uuid::new_v4().to_string();
        let tag_id = Uuid::new_v4().to_string();

        {
            let conn = staging_storage.connection_mut();
            conn.execute_batch("PRAGMA wal_autocheckpoint = 0;")
                .expect("disable WAL autocheckpoint");
            conn.execute(
                "INSERT INTO projects (
                    id, title, sort_key, project_type, status, flagged, created_at, modified_at
                 ) VALUES (?1, ?2, 'a0', 'parallel', 'active', 1, ?3, ?3)",
                [project_id.as_str(), "旧版迁移项目", now],
            )
            .expect("insert legacy flagged project");
            conn.execute(
                "INSERT INTO tasks (
                    id, title, project_id, order_mode, sort_key, flagged, created_at, modified_at
                 ) VALUES (?1, ?2, NULL, 'parallel', 'a0', 0, ?3, ?3)",
                [inbox_task_id.as_str(), "旧版收件箱待办", now],
            )
            .expect("insert legacy inbox task");
            conn.execute(
                "INSERT INTO tasks (
                    id, title, project_id, order_mode, sort_key, flagged, created_at, modified_at
                 ) VALUES (?1, ?2, ?3, 'parallel', 'a1', 0, ?4, ?4)",
                [
                    project_task_id.as_str(),
                    "继承旗标的子任务",
                    project_id.as_str(),
                    now,
                ],
            )
            .expect("insert legacy project task");
            conn.execute(
                "INSERT INTO tasks (
                    id, title, project_id, order_mode, sort_key, flagged, created_at, modified_at, deleted_at
                 ) VALUES (?1, ?2, NULL, 'parallel', 'a2', 1, ?3, ?3, ?3)",
                [deleted_task_id.as_str(), "软删除旧任务", now],
            )
            .expect("insert soft-deleted legacy task");
            conn.execute(
                "INSERT INTO tags (
                    id, title, sort_key, status, created_at, modified_at
                 ) VALUES (?1, ?2, 'a0', 'active', ?3, ?3)",
                [tag_id.as_str(), "迁移测试标签", now],
            )
            .expect("insert legacy active tag");
        }

        let staging_wal = wal_sidecar_path(&staging_db);
        assert!(
            staging_wal.is_file()
                && fs::metadata(&staging_wal).expect("stat staging WAL").len() > 0,
            "staging DB must have a non-empty uncheckpointed -wal file"
        );

        // Snapshot both main `.db` and uncheckpointed `-wal` into `<data_root>/app.fovea.desktop/`
        // before closing `staging_storage` (which would otherwise checkpoint on clean drop),
        // faithfully simulating a legacy directory with uncheckpointed WAL frames on disk.
        let data_root = root.join("data-root");
        let legacy_db = legacy_database_path_from(&data_root);
        let legacy_dir = legacy_db.parent().expect("legacy DB parent dir");
        fs::create_dir_all(legacy_dir).expect("create legacy dir");
        fs::copy(&staging_db, &legacy_db).expect("copy legacy main db");
        fs::copy(&staging_wal, wal_sidecar_path(&legacy_db)).expect("copy legacy wal sidecar");

        // Confirm that copying only the main `.db` without `-wal` would miss the WAL rows.
        let main_only_db = root.join("verify-main-only").join(DATABASE_FILENAME);
        fs::create_dir_all(main_only_db.parent().unwrap()).expect("create main-only dir");
        fs::copy(&staging_db, &main_only_db).expect("copy main db without wal");
        drop(staging_storage);

        let main_only_counts = Storage::open(&main_only_db)
            .expect("open main-only DB")
            .get_workspace_counts()
            .expect("query main-only counts");
        assert_eq!(
            main_only_counts.inbox_tasks, 0,
            "test precondition: committed rows must reside in -wal rather than main .db"
        );

        // 2. Open via the injectable data-root migration path and verify full data fidelity.
        let app = open_app_for_data_root(&data_root, "windows")
            .expect("legacy database with WAL should auto-migrate and open cleanly");
        let new_db = data_root.join("Fovea").join(DATABASE_FILENAME);
        assert!(
            new_db.is_file(),
            "migrated database should exist at new path"
        );
        assert!(
            legacy_db.is_file(),
            "legacy database must be preserved untouched as a safety fallback"
        );
        assert_eq!(app.journal_mode(), "WAL");
        assert_eq!(app.counts().inbox_tasks, 1);
        assert_eq!(app.counts().active_projects, 1);
        assert_eq!(app.counts().active_tags, 1);
        assert_eq!(app.counts().flagged_tasks, 1);
        assert_eq!(app.counts().schema_version, SCHEMA_VERSION);

        let migrated_title: String = app
            .storage()
            .connection()
            .query_row(
                "SELECT title FROM tasks WHERE id = ?1",
                [&inbox_task_id],
                |row| row.get(0),
            )
            .expect("migrated inbox task should exist in new database");
        assert_eq!(migrated_title, "旧版收件箱待办");
        assert_no_staged_temp_files(new_db.parent().expect("new DB parent dir"));

        drop(app);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn does_not_overwrite_new_database_when_both_new_and_legacy_exist() {
        let root = unique_test_dir("legacy-coexist");
        let data_root = root.join("data-root");
        let legacy_db = legacy_database_path_from(&data_root);
        let new_db = data_root.join("Fovea").join(DATABASE_FILENAME);
        let now = "2026-12-03T10:30:00.000Z";

        // Populate legacy DB with two tasks.
        {
            let legacy = Storage::open(&legacy_db).expect("create legacy DB");
            for (idx, title) in ["旧库任务一", "旧库任务二"].iter().enumerate() {
                legacy
                    .connection()
                    .execute(
                        "INSERT INTO tasks (
                            id, title, project_id, order_mode, sort_key, flagged, created_at, modified_at
                         ) VALUES (?1, ?2, NULL, 'parallel', ?3, 0, ?4, ?4)",
                        [
                            Uuid::new_v4().to_string().as_str(),
                            *title,
                            &format!("a{idx}"),
                            now,
                        ],
                    )
                    .expect("insert legacy task");
            }
        }

        // Populate new DB with a single distinct task.
        let new_task_id = Uuid::new_v4().to_string();
        {
            let current = Storage::open(&new_db).expect("create new DB");
            current
                .connection()
                .execute(
                    "INSERT INTO tasks (
                        id, title, project_id, order_mode, sort_key, flagged, created_at, modified_at
                     ) VALUES (?1, ?2, NULL, 'parallel', 'a0', 0, ?3, ?3)",
                    [new_task_id.as_str(), "新版独立任务", now],
                )
                .expect("insert new DB task");
        }

        let migrated = migrate_legacy_database_if_needed(&new_db, &legacy_db)
            .expect("coexisting check should succeed");
        assert!(
            !migrated,
            "migration must not run when new database already exists"
        );

        let app = open_app_for_data_root(&data_root, "windows")
            .expect("opening with both DBs present should open existing new DB");
        assert_eq!(app.counts().inbox_tasks, 1);
        let title: String = app
            .storage()
            .connection()
            .query_row(
                "SELECT title FROM tasks WHERE id = ?1",
                [&new_task_id],
                |row| row.get(0),
            )
            .expect("existing new database content must remain intact");
        assert_eq!(title, "新版独立任务");

        drop(app);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn opens_fresh_database_when_neither_new_nor_legacy_exists() {
        let root = unique_test_dir("fresh-init");
        let data_root = root.join("data-root");

        let app = open_app_for_data_root(&data_root, "linux")
            .expect("fresh data root should initialize new SQLite WAL DB");
        assert!(data_root.join("fovea").join(DATABASE_FILENAME).is_file());
        assert!(!legacy_database_path_from(&data_root).exists());
        assert_eq!(app.journal_mode(), "WAL");
        assert_eq!(app.counts().inbox_tasks, 0);
        assert_eq!(app.counts().schema_version, SCHEMA_VERSION);

        drop(app);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn concurrent_and_raced_migration_never_overwrites_winner_database() {
        let now = "2026-12-03T12:00:00.000Z";

        // Part A: Deterministic race window right before `hard_link`.
        // Process B stages and validates its backup; before B publishes, Process A wins
        // publication and inserts a brand-new task into `new_db`. Process B's `hard_link` must
        // observe `AlreadyExists`, clean up its staged file, and preserve A's new task intact.
        {
            let root = unique_test_dir("raced-migration");
            let data_root = root.join("data-root");
            let legacy_db = legacy_database_path_from(&data_root);
            let new_db = data_root.join("Fovea").join(DATABASE_FILENAME);
            let legacy_task_id = Uuid::new_v4().to_string();
            let winner_task_id = Uuid::new_v4().to_string();

            {
                let legacy = Storage::open(&legacy_db).expect("create legacy DB");
                insert_inbox_task(&legacy, &legacy_task_id, "旧库历史待办", "a0", now);
            }

            let winner_published =
                migrate_legacy_database_with_hook(&new_db, &legacy_db, |staged_path| {
                    assert!(
                        staged_path.is_file(),
                        "staged snapshot should exist and be validated before publish"
                    );
                    let published_by_a = migrate_legacy_database_if_needed(&new_db, &legacy_db)
                        .expect("racing winner process A should publish cleanly");
                    assert!(published_by_a, "process A should win atomic publication");

                    let winner_storage =
                        Storage::open(&new_db).expect("winner process A opens published new DB");
                    insert_inbox_task(
                        &winner_storage,
                        &winner_task_id,
                        "并发胜出进程新增任务",
                        "a1",
                        now,
                    );
                })
                .expect("losing process B should gracefully yield on AlreadyExists");

            assert!(
                !winner_published,
                "losing process B must report Ok(false) when winner A already published new_db"
            );
            assert_no_staged_temp_files(new_db.parent().expect("new DB parent dir"));

            let app = open_app_with_migration(&new_db, &legacy_db)
                .expect("opening published DB after race should succeed");
            assert_eq!(app.counts().inbox_tasks, 2);
            let winner_title: String = app
                .storage()
                .connection()
                .query_row(
                    "SELECT title FROM tasks WHERE id = ?1",
                    [&winner_task_id],
                    |row| row.get(0),
                )
                .expect("winner process A's newly written task must never be overwritten");
            assert_eq!(winner_title, "并发胜出进程新增任务");

            drop(app);
            let _ = fs::remove_dir_all(&root);
        }

        // Part B: Real simultaneous multi-threaded migration race with a Barrier.
        {
            let root = unique_test_dir("parallel-migration");
            let data_root = root.join("data-root");
            let legacy_db = legacy_database_path_from(&data_root);
            let new_db = data_root.join("Fovea").join(DATABASE_FILENAME);
            let legacy_task_id = Uuid::new_v4().to_string();

            {
                let legacy = Storage::open(&legacy_db).expect("create legacy DB");
                insert_inbox_task(&legacy, &legacy_task_id, "多线程并发迁移任务", "a0", now);
            }

            let barrier = Arc::new(Barrier::new(2));
            let mut handles = Vec::new();
            for _ in 0..2 {
                let barrier = Arc::clone(&barrier);
                let new_db = new_db.clone();
                let legacy_db = legacy_db.clone();
                handles.push(thread::spawn(move || {
                    barrier.wait();
                    let won = migrate_legacy_database_if_needed(&new_db, &legacy_db)
                        .expect("concurrent migration call must not fail");
                    let app = FoveaApp::open(&new_db)
                        .expect("both concurrent processes should open migrated DB cleanly");
                    assert_eq!(app.counts().inbox_tasks, 1);
                    won
                }));
            }

            let winners: usize = handles
                .into_iter()
                .map(|handle| usize::from(handle.join().expect("migration thread panicked")))
                .sum();
            assert_eq!(
                winners, 1,
                "exactly one concurrent migrator must win atomic hard_link publication"
            );
            assert_no_staged_temp_files(new_db.parent().expect("new DB parent dir"));

            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn corrupt_legacy_database_missing_tasks_table_fails_without_publishing_new_db() {
        let root = unique_test_dir("corrupt-legacy");
        let data_root = root.join("data-root");
        let legacy_db = legacy_database_path_from(&data_root);
        let new_db = data_root.join("Fovea").join(DATABASE_FILENAME);

        // Seed a corrupted legacy DB that claims `user_version = 1` yet is missing `tasks`.
        {
            let corrupt = Storage::open(&legacy_db).expect("initialize baseline legacy DB");
            corrupt
                .connection()
                .execute_batch("PRAGMA foreign_keys = OFF; DROP TABLE tasks;")
                .expect("drop tasks table while preserving user_version = 1");
            assert_eq!(
                corrupt.schema_version().expect("query schema_version"),
                SCHEMA_VERSION
            );
        }

        let err = match open_app_for_data_root(&data_root, "windows") {
            Ok(_) => panic!("corrupt legacy DB missing tasks table must fail pre-publish check"),
            Err(err) => err,
        };
        assert!(
            matches!(err, AppError::Core(_)) && err.to_string().contains("tasks"),
            "expected CoreError mentioning missing `tasks` table from startup query validation, got: {err:?}"
        );
        assert!(
            !new_db.exists(),
            "corrupt legacy DB must never be published to new_path"
        );
        assert_no_staged_temp_files(new_db.parent().expect("new DB parent dir"));

        // Simulating an app restart must still fail cleanly instead of opening a corrupt new DB.
        let retry_err = match open_app_for_data_root(&data_root, "windows") {
            Ok(_) => panic!("restart must continue failing until corrupt legacy DB is resolved"),
            Err(err) => err,
        };
        assert!(
            matches!(retry_err, AppError::Core(_)) && retry_err.to_string().contains("tasks"),
            "expected missing `tasks` CoreError on retry, got: {retry_err:?}"
        );
        assert!(!new_db.exists());
        assert_no_staged_temp_files(new_db.parent().expect("new DB parent dir"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn probe_regular_file_propagates_non_not_found_errors_and_blocks_fresh_db_creation() {
        let root = unique_test_dir("probe-strict");
        let regular_file = root.join("sample.db");
        fs::write(&regular_file, b"sqlite").expect("create regular file");
        let missing_file = root.join("does-not-exist.db");
        let occupied_dir = root.join("occupied-dir");
        fs::create_dir_all(&occupied_dir).expect("create directory");

        assert!(probe_regular_file(&regular_file).expect("regular file probe"));
        assert!(!probe_regular_file(&missing_file).expect("missing file probe"));

        let dir_err = probe_regular_file(&occupied_dir)
            .expect_err("directory path must return InvalidDatabasePath");
        assert!(
            matches!(dir_err, AppError::InvalidDatabasePath { .. }),
            "unexpected error for directory: {dir_err:?}"
        );

        let perm_err = classify_metadata_result(
            &missing_file,
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "access denied",
            )),
        )
        .expect_err("PermissionDenied must never be swallowed as NotFound");
        assert!(
            matches!(
                perm_err,
                AppError::DatabaseIo { ref source, .. }
                    if source.kind() == io::ErrorKind::PermissionDenied
            ),
            "expected DatabaseIo(PermissionDenied), got: {perm_err:?}"
        );

        let not_found = classify_metadata_result(
            &missing_file,
            Err(io::Error::new(io::ErrorKind::NotFound, "not found")),
        )
        .expect("NotFound should classify as Ok(false)");
        assert!(!not_found);

        // 1. When `legacy_path` is occupied by a directory, startup must fail and MUST NOT
        //    create a fresh empty database at `new_path` that would shadow legacy data.
        let data_root = root.join("legacy-dir-case");
        let legacy_db = legacy_database_path_from(&data_root);
        let new_db = data_root.join("Fovea").join(DATABASE_FILENAME);
        fs::create_dir_all(&legacy_db).expect("occupy legacy_path with a directory");

        let err = match open_app_for_data_root(&data_root, "windows") {
            Ok(_) => panic!("directory at legacy_path must abort startup"),
            Err(err) => err,
        };
        assert!(
            matches!(err, AppError::InvalidDatabasePath { .. }),
            "expected InvalidDatabasePath for legacy directory, got: {err:?}"
        );
        assert!(
            !new_db.exists(),
            "startup must never create a fresh empty DB when legacy_path probe fails"
        );

        // 2. When `new_path` itself is occupied by a directory, migration/open must fail.
        let new_dir_root = root.join("new-dir-case");
        let blocked_new_db = new_dir_root.join("Fovea").join(DATABASE_FILENAME);
        fs::create_dir_all(&blocked_new_db).expect("occupy new_path with a directory");
        let new_dir_err = match open_app_for_data_root(&new_dir_root, "windows") {
            Ok(_) => panic!("directory at new_path must abort startup"),
            Err(err) => err,
        };
        assert!(matches!(new_dir_err, AppError::InvalidDatabasePath { .. }));

        // 3. Real OS non-NotFound error (NUL byte in path -> InvalidInput) on `legacy_path`
        //    must propagate DatabaseIo and refuse to create a fresh DB at `new_path`.
        let io_err_new_db = root
            .join("io-err-case")
            .join("Fovea")
            .join(DATABASE_FILENAME);
        let invalid_legacy_path = Path::new("invalid\0legacy.db");
        let io_err = match open_app_with_migration(&io_err_new_db, invalid_legacy_path) {
            Ok(_) => panic!("invalid legacy path must propagate OS metadata error"),
            Err(err) => err,
        };
        assert!(
            matches!(io_err, AppError::DatabaseIo { .. }),
            "expected DatabaseIo for invalid OS metadata path, got: {io_err:?}"
        );
        assert!(
            !io_err_new_db.exists(),
            "startup must never create a fresh DB when legacy metadata fails with OS error"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
