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

use std::path::Path;

use cpui::{Appearance, BaseColor, Color, Locale, Options, Theme};
use fovea_core::Storage;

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

/// Automatically migrates a legacy Tauri (`app.fovea.desktop/fovea.db`) SQLite database to
/// `new_path` when `new_path` does not yet exist and `legacy_path` is an existing regular file.
///
/// Opens `legacy_path` via [`Storage::open`] so any uncheckpointed `.db-wal` transactions are
/// safely replayed, then writes a consistent atomic snapshot to `new_path` via
/// [`Storage::backup_to`]. Legacy files are left untouched as a safety fallback.
///
/// Returns `Ok(true)` if a migration occurred, or `Ok(false)` if no migration was needed.
pub fn migrate_legacy_database_if_needed(new_path: &Path, legacy_path: &Path) -> AppResult<bool> {
    if new_path.exists() || !legacy_path.is_file() {
        return Ok(false);
    }

    let legacy_storage = Storage::open(legacy_path)?;
    legacy_storage.backup_to(new_path)?;
    drop(legacy_storage);
    Ok(true)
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
    use std::path::{Path, PathBuf};

    use fovea_core::{SCHEMA_VERSION, Storage};
    use uuid::Uuid;

    use super::{
        DATABASE_FILENAME, legacy_database_path_from, migrate_legacy_database_if_needed,
        open_app_for_data_root,
    };

    fn unique_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fovea-app-{tag}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create isolated test temp dir");
        dir
    }

    fn wal_sidecar_path(db_path: &Path) -> PathBuf {
        let mut os = db_path.as_os_str().to_os_string();
        os.push("-wal");
        PathBuf::from(os)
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
}
