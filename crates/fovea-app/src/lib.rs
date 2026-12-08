//! Pure Rust + CPUI immediate-mode desktop interface layer for Fovea.
//!
//! `fovea-app` owns the Simplified Chinese 3-pane GTD layout (navigation sidebar,
//! central task stage with native IME quick-capture input, and right-hand inspector),
//! desktop keyboard shortcuts, and platform-appropriate SQLite database path resolution.
//! Core domain rules and SQLite WAL persistence are invoked directly in-process from
//! `fovea-core` with zero IPC overhead.

pub mod app;
pub mod app_icon;
mod appear;
pub mod cleanup_grace;
pub mod context_menu;
pub mod data_transfer;
pub mod display_popover;
pub mod drag_drop;
mod drawer;
pub mod error;
pub mod focus_mode;
pub mod forecast_ui;
pub mod global_hotkey;
pub mod inline_edit;
mod inspector;
pub mod multi_select;
pub mod nav_layout;
pub mod note_links;
pub mod notifier;
mod outline;
pub mod outline_clipboard;
pub mod paths;
pub mod perspective_editor;
pub mod perspective_ui;
pub mod preferences_ui;
pub mod quick_entry_ui;
pub mod quick_open;
pub mod rail_and_archive;
pub mod repeat_ui;
pub mod review_ui;
pub mod search_ui;
pub mod shortcuts_ui;
mod single_instance;
pub mod subtask_tree;
pub mod tag_inspector;
mod text_edit;
mod theme;
mod tray;
pub mod undo;
pub mod views;
mod widgets;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use cpui::{Appearance, Locale, Options};
use fovea_core::{CoreError, Storage};
use uuid::Uuid;

pub use app::FoveaApp;
pub use error::{AppError, AppResult};
pub use paths::{
    BACKUP_DIR_NAME, DATABASE_FILENAME, LEGACY_DATA_DIR_NAME, backup_dir_for_database,
    default_data_dir, default_database_path, default_legacy_database_path,
    legacy_database_path_from,
};
pub use views::{AppCommand, BuiltInView, default_keymap};

/// Default logical window dimensions `(width, height)` for the Fovea desktop shell.
pub const DEFAULT_WINDOW_SIZE: (f32, f32) = (1120.0, 740.0);

/// Minimum logical window dimensions `(width, height)` preserving usable 3-pane geometry.
pub const MIN_WINDOW_SIZE: (f32, f32) = (840.0, 560.0);

/// Builds the default [`cpui::Options`] for Fovea's main desktop window.
pub fn window_options() -> Options {
    let light = theme::fovea_light_theme();
    let dark = theme::fovea_dark_theme();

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

const SQLITE_WAL_SIDECAR_SUFFIXES: [&str; 2] = ["-wal", "-shm"];

fn sqlite_sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Strictly probes SQLite's companion `-wal` and `-shm` sidecar files for `db_path`.
///
/// Uses [`probe_regular_file`] (`std::fs::metadata`) so `ErrorKind::NotFound` is distinguished
/// cleanly from permission denials, OS I/O errors, or directory/non-regular path conflicts.
fn probe_existing_wal_sidecars(db_path: &Path) -> AppResult<Vec<PathBuf>> {
    let mut existing = Vec::new();
    for suffix in SQLITE_WAL_SIDECAR_SUFFIXES {
        let sidecar_path = sqlite_sidecar_path(db_path, suffix);
        if probe_regular_file(&sidecar_path)? {
            existing.push(sidecar_path);
        }
    }
    Ok(existing)
}

/// Probes whether `db_path` already exists as a regular file and, when it is absent, guards
/// against orphaned `-wal` / `-shm` sidecar remnants that SQLite would otherwise replay against a
/// newly created or published database.
///
/// Concurrency disambiguation: if any `-wal` / `-shm` sidecar is detected after an initial miss on
/// `db_path`, `db_path` is immediately re-probed. If `db_path` now exists (`Ok(true)`), another
/// concurrent process published the database and opened WAL in the meantime, so this helper
/// returns `Ok(true)` without raising an orphan error. Only when `db_path` is still missing does
/// it fail with [`AppError::OrphanDatabaseSidecar`] while leaving all existing files untouched.
pub(crate) fn probe_target_database_without_orphan_sidecars(db_path: &Path) -> AppResult<bool> {
    probe_target_database_without_orphan_sidecars_with_hook(db_path, || {})
}

fn probe_target_database_without_orphan_sidecars_with_hook<F>(
    db_path: &Path,
    after_initial_miss: F,
) -> AppResult<bool>
where
    F: FnOnce(),
{
    if probe_regular_file(db_path)? {
        return Ok(true);
    }

    after_initial_miss();

    let sidecars = probe_existing_wal_sidecars(db_path)?;
    if sidecars.is_empty() {
        return Ok(false);
    }

    // Re-check `db_path` immediately: a concurrent process may have just published `db_path` and
    // opened WAL mode between our first `db_path` probe and the sidecar probe.
    if probe_regular_file(db_path)? {
        return Ok(true);
    }

    Err(AppError::OrphanDatabaseSidecar {
        db_path: db_path.to_path_buf(),
        sidecars,
    })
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
/// 1. Strictly probes `new_path` (including orphaned `-wal` / `-shm` sidecar protection with
///    concurrent-publish disambiguation) and `legacy_path` via [`probe_regular_file`] so
///    permission, directory, or orphan-WAL conflicts are never silently treated as missing files.
/// 2. Opens `legacy_path` via [`Storage::open`] (replaying any uncheckpointed `.db-wal` frames),
///    writes an isolated staged snapshot (`<filename>.migrate-<pid>-<uuid>.tmp`) in `new_path`'s
///    parent directory via [`Storage::backup_to`], and drops `legacy_storage`.
/// 3. Validates the staged snapshot via [`Storage::open`], [`Storage::get_workspace_counts`],
///    [`Storage::journal_mode`], and a `TRUNCATE` WAL checkpoint BEFORE publishing, cleaning up
///    the staged file and sidecars on failure without touching `new_path`.
/// 4. Re-checks `new_path` and its `-wal` / `-shm` sidecars immediately before publishing (blocking
///    orphan sidecars without deleting them, while yielding cleanly if a concurrent process
///    already published `new_path`), then publishes atomically without overwriting using
///    [`std::fs::hard_link`]: if a concurrent process already published `new_path`
///    (`AlreadyExists`), this call leaves `new_path` intact, cleans up its staged snapshot, and
///    returns `Ok(false)`.
///
/// Legacy files are left untouched as a safety fallback. Returns `Ok(true)` if this call
/// published the migrated database, or `Ok(false)` if `new_path` already existed or no legacy
/// database was present.
pub fn migrate_legacy_database_if_needed(new_path: &Path, legacy_path: &Path) -> AppResult<bool> {
    migrate_legacy_database_with_hooks(new_path, legacy_path, |_| {}, |_| {})
}

fn migrate_legacy_database_with_hooks<F1, F2>(
    new_path: &Path,
    legacy_path: &Path,
    before_pre_publish_check: F1,
    before_publish: F2,
) -> AppResult<bool>
where
    F1: FnOnce(&Path),
    F2: FnOnce(&Path),
{
    if probe_target_database_without_orphan_sidecars(new_path)? {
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

    before_pre_publish_check(&staged_path);

    // Critical pre-publish guard: abort if an orphan `-wal` / `-shm` appeared while staging
    // (preserving the remnant and cleaning only `staged_path`), or yield cleanly if a concurrent
    // process already published `new_path` and initialized WAL.
    if probe_target_database_without_orphan_sidecars(new_path)? {
        return Ok(false);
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
/// the user exits.
///
/// Only one instance runs per user and database: a second launch asks the running instance to
/// show its window and returns `Ok(())` without opening the database. On Windows the app resides
/// in the system tray (`F-05`): closing the window hides it there, and the tray menu's `退出`
/// ends the process.
pub fn run() -> AppResult<()> {
    let (db_path, legacy_path) = paths::default_database_paths()?;
    // Taken before the database is touched (migration included) so two processes never write
    // it; released by the OS even if this process crashes.
    let instance_key = single_instance::instance_key_for_database(&db_path);
    let _instance_lock = match single_instance::acquire(&instance_key) {
        single_instance::InstanceRole::Primary(lock) => lock,
        single_instance::InstanceRole::Secondary => {
            let _ =
                single_instance::activate_primary(&instance_key, single_instance::ACTIVATION_WAIT);
            return Ok(());
        }
    };
    // Started before the database opens so due notifications raised while opening already show
    // on the tray icon rather than on a second one; dropped (removing the icon) after the window.
    let tray_host = tray::TrayHost::start(&instance_key);
    let mut app = open_app_with_migration(&db_path, &legacy_path)?;
    // A failed backup must never keep the user out of their data: the failure is surfaced in
    // the app's error banner instead of aborting startup.
    if let Some(backup_dir) = backup_dir_for_database(&db_path) {
        let _ = app.enable_daily_backups(backup_dir);
    }
    // --- F-03 global quick-entry hotkey (begin) ---
    // Opt-in for the real desktop window only. Loads the persisted hotkey setting (`None` when
    // disabled, otherwise registers the configured combo) and attaches a runtime-rebindable
    // controller so changes in Preferences immediately unregister the old key and bind the new
    // one without restarting. Dropping the guard after `cpui::run` returns unregisters cleanly.
    let _quick_entry_hotkey = app.enable_persisted_global_quick_entry_hotkey();
    // --- F-03 global quick-entry hotkey (end) ---
    let initial_appearance = app.initial_appearance();
    let wake_slot = app.attach_desktop_wake_slot();
    if let Some(host) = &tray_host {
        app.enable_tray_mode(host.link());
        host.install_background_waker(&wake_slot);
    }
    app.enable_window_icon();
    let _wake_guard = DesktopWakeGuard::start(wake_slot);
    cpui::run(window_options().appearance(initial_appearance), app)?;
    Ok(())
}

/// RAII background timer thread for real desktop windows (`cpui::run`).
///
/// Sleeps at 0% CPU on a [`std::sync::Condvar`] until the earliest scheduled temporal boundary
/// (due notification minute/snooze expiry, intra-day `defer_at`/`due_at` unlock, or local
/// midnight), then wakes the resting CPUI/winit window cleanly without setting continuous
/// `repaint = true`. Never spawned during headless `cpui::Offscreen` tests.
struct DesktopWakeGuard {
    slot: std::sync::Arc<(std::sync::Mutex<app::WakeScheduleState>, std::sync::Condvar)>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl DesktopWakeGuard {
    fn start(
        slot: std::sync::Arc<(std::sync::Mutex<app::WakeScheduleState>, std::sync::Condvar)>,
    ) -> Self {
        let worker_slot = std::sync::Arc::clone(&slot);
        let worker = std::thread::Builder::new()
            .name("fovea-wake-timer".to_string())
            .spawn(move || {
                let (lock, cvar) = &*worker_slot;
                loop {
                    let waker_to_fire = {
                        let mut state =
                            lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        loop {
                            if state.stopped {
                                return;
                            }
                            let Some(deadline) = state.next_wakeup_at else {
                                state = cvar
                                    .wait(state)
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                continue;
                            };
                            let now = chrono::Utc::now();
                            if now >= deadline {
                                state.next_wakeup_at = None;
                                break state.waker.clone();
                            }
                            let wait_dur = deadline
                                .signed_duration_since(now)
                                .to_std()
                                .unwrap_or_else(|_| std::time::Duration::from_millis(50))
                                .min(std::time::Duration::from_secs(60));
                            let (next_state, _) = cvar
                                .wait_timeout(state, wait_dur)
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            state = next_state;
                        }
                    };
                    if let Some(waker) = waker_to_fire {
                        waker.wake();
                    } else {
                        #[cfg(target_os = "windows")]
                        win32_wake_process_windows();
                    }
                }
            })
            .ok();
        Self { slot, worker }
    }
}

impl Drop for DesktopWakeGuard {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.slot;
            let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            state.stopped = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(target_os = "windows")]
fn win32_wake_process_windows() {
    use std::ffi::c_void;
    use std::ptr::null;

    type Hwnd = *mut c_void;
    type Bool = i32;
    type Dword = u32;
    type Lparam = isize;
    type Wparam = usize;
    type EnumWindowsProc = unsafe extern "system" fn(Hwnd, Lparam) -> Bool;

    const WM_NULL: u32 = 0x0000;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcessId() -> Dword;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(lp_enum_func: EnumWindowsProc, l_param: Lparam) -> Bool;
        fn GetWindowThreadProcessId(h_wnd: Hwnd, lpdw_process_id: *mut Dword) -> Dword;
        fn IsWindowVisible(h_wnd: Hwnd) -> Bool;
        fn InvalidateRect(h_wnd: Hwnd, lp_rect: *const c_void, b_erase: Bool) -> Bool;
        fn PostMessageW(h_wnd: Hwnd, msg: u32, w_param: Wparam, l_param: Lparam) -> Bool;
    }

    unsafe extern "system" fn enum_callback(hwnd: Hwnd, l_param: Lparam) -> Bool {
        let target_pid = l_param as Dword;
        let mut window_pid: Dword = 0;
        // SAFETY: `hwnd` is supplied by `EnumWindows` and `window_pid` is a valid stack pointer.
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut window_pid);
            if window_pid == target_pid && IsWindowVisible(hwnd) != 0 {
                let _ = InvalidateRect(hwnd, null(), 0);
                let _ = PostMessageW(hwnd, WM_NULL, 0, 0);
            }
        }
        1
    }

    // SAFETY: `GetCurrentProcessId` is always safe; `EnumWindows` synchronously invokes
    // `enum_callback` for each top-level window (never enumerating `HWND_MESSAGE`).
    unsafe {
        let pid = GetCurrentProcessId();
        let _ = EnumWindows(enum_callback, pid as Lparam);
    }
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
        migrate_legacy_database_if_needed, migrate_legacy_database_with_hooks,
        open_app_for_data_root, open_app_with_migration, probe_regular_file,
        probe_target_database_without_orphan_sidecars,
        probe_target_database_without_orphan_sidecars_with_hook, sqlite_sidecar_path,
    };

    fn unique_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fovea-app-{tag}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create isolated test temp dir");
        dir
    }

    fn wal_sidecar_path(db_path: &Path) -> PathBuf {
        sqlite_sidecar_path(db_path, "-wal")
    }

    fn shm_sidecar_path(db_path: &Path) -> PathBuf {
        sqlite_sidecar_path(db_path, "-shm")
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

            let winner_published = migrate_legacy_database_with_hooks(
                &new_db,
                &legacy_db,
                |_| {},
                |staged_path| {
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
                },
            )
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

    #[test]
    fn blocks_migration_when_target_db_missing_but_orphan_wal_or_shm_exists() {
        let root = unique_test_dir("orphan-wal-migration");
        let now = "2026-12-03T14:00:00.000Z";

        // Case 1: Orphan `fovea.db-wal` present in target dir while `fovea.db` is missing and a
        // valid legacy DB exists. Migration must refuse to publish and preserve both files intact.
        {
            let data_root = root.join("wal-only");
            let legacy_db = legacy_database_path_from(&data_root);
            let new_db = data_root.join("Fovea").join(DATABASE_FILENAME);
            let new_wal = wal_sidecar_path(&new_db);
            let legacy_task_id = Uuid::new_v4().to_string();

            {
                let legacy = Storage::open(&legacy_db).expect("create legacy DB");
                insert_inbox_task(&legacy, &legacy_task_id, "受保护的旧库任务", "a0", now);
            }
            let legacy_bytes_before = fs::read(&legacy_db).expect("read legacy DB bytes");

            let orphan_wal_bytes = b"orphan-sqlite-wal-remnant-bytes".to_vec();
            fs::create_dir_all(new_db.parent().expect("new DB parent dir"))
                .expect("create target dir");
            fs::write(&new_wal, &orphan_wal_bytes).expect("plant orphan -wal sidecar");

            let err = match open_app_for_data_root(&data_root, "windows") {
                Ok(_) => panic!("orphan -wal without main DB must block legacy migration"),
                Err(err) => err,
            };
            match &err {
                AppError::OrphanDatabaseSidecar { db_path, sidecars } => {
                    assert_eq!(db_path, &new_db);
                    assert_eq!(sidecars, std::slice::from_ref(&new_wal));
                }
                other => panic!("expected OrphanDatabaseSidecar, got: {other:?}"),
            }
            let msg = err.to_string();
            assert!(
                msg.contains("fovea.db-wal") && msg.contains("孤立"),
                "error message should clearly name the orphan -wal file in Chinese: {msg}"
            );

            assert!(
                !new_db.exists(),
                "migration must not publish new_db while orphan -wal exists"
            );
            assert_eq!(
                fs::read(&new_wal).expect("orphan -wal must remain untouched"),
                orphan_wal_bytes
            );
            assert_eq!(
                fs::read(&legacy_db).expect("legacy DB must remain untouched"),
                legacy_bytes_before
            );
            assert_no_staged_temp_files(new_db.parent().expect("new DB parent dir"));

            // Verify legacy DB still opens cleanly with its original data intact.
            let legacy_check = Storage::open(&legacy_db).expect("reopen untouched legacy DB");
            assert_eq!(
                legacy_check
                    .get_workspace_counts()
                    .expect("query legacy counts")
                    .inbox_tasks,
                1
            );
        }

        // Case 2: Both orphan `fovea.db-wal` and `fovea.db-shm` present; both are reported and
        // preserved intact. Also cover `-shm`-only remnant.
        {
            let data_root = root.join("wal-and-shm");
            let legacy_db = legacy_database_path_from(&data_root);
            let new_db = data_root.join("Fovea").join(DATABASE_FILENAME);
            let new_wal = wal_sidecar_path(&new_db);
            let new_shm = shm_sidecar_path(&new_db);

            {
                let legacy = Storage::open(&legacy_db).expect("create legacy DB");
                insert_inbox_task(
                    &legacy,
                    &Uuid::new_v4().to_string(),
                    "旧库双残留保护任务",
                    "a0",
                    now,
                );
            }

            let wal_bytes = b"orphan-wal-payload".to_vec();
            let shm_bytes = b"orphan-shm-payload".to_vec();
            fs::create_dir_all(new_db.parent().expect("new DB parent dir"))
                .expect("create target dir");
            fs::write(&new_wal, &wal_bytes).expect("plant orphan -wal");
            fs::write(&new_shm, &shm_bytes).expect("plant orphan -shm");

            let err = match open_app_for_data_root(&data_root, "windows") {
                Ok(_) => panic!("orphan -wal and -shm must block legacy migration"),
                Err(err) => err,
            };
            match &err {
                AppError::OrphanDatabaseSidecar { db_path, sidecars } => {
                    assert_eq!(db_path, &new_db);
                    assert_eq!(sidecars, &[new_wal.clone(), new_shm.clone()]);
                }
                other => panic!("expected OrphanDatabaseSidecar, got: {other:?}"),
            }
            assert!(!new_db.exists());
            assert_eq!(fs::read(&new_wal).expect("wal untouched"), wal_bytes);
            assert_eq!(fs::read(&new_shm).expect("shm untouched"), shm_bytes);

            // Removing only `-wal` leaves orphan `-shm`, which must still block migration.
            fs::remove_file(&new_wal).expect("remove test -wal");
            let shm_only_err = match open_app_for_data_root(&data_root, "windows") {
                Ok(_) => panic!("orphan -shm alone must still block legacy migration"),
                Err(err) => err,
            };
            match &shm_only_err {
                AppError::OrphanDatabaseSidecar { db_path, sidecars } => {
                    assert_eq!(db_path, &new_db);
                    assert_eq!(sidecars, std::slice::from_ref(&new_shm));
                }
                other => panic!("expected OrphanDatabaseSidecar for -shm, got: {other:?}"),
            }
            assert!(!new_db.exists());
            assert_eq!(fs::read(&new_shm).expect("shm untouched"), shm_bytes);
            assert!(legacy_db.is_file());
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn blocks_fresh_creation_when_target_db_missing_but_orphan_wal_or_shm_exists() {
        let root = unique_test_dir("orphan-wal-fresh");
        let data_root = root.join("data-root");
        let new_db = data_root.join("Fovea").join(DATABASE_FILENAME);
        let new_wal = wal_sidecar_path(&new_db);
        let new_shm = shm_sidecar_path(&new_db);
        let orphan_wal_bytes = b"stray-wal-from-another-db".to_vec();

        fs::create_dir_all(new_db.parent().expect("new DB parent dir")).expect("create target dir");
        fs::write(&new_wal, &orphan_wal_bytes).expect("plant orphan -wal without legacy DB");
        assert!(!legacy_database_path_from(&data_root).exists());

        // 1. Startup via `open_app_for_data_root` must reject creating a fresh DB.
        let err = match open_app_for_data_root(&data_root, "windows") {
            Ok(_) => panic!("orphan -wal must block fresh DB initialization"),
            Err(err) => err,
        };
        assert!(
            matches!(
                err,
                AppError::OrphanDatabaseSidecar { ref db_path, ref sidecars }
                    if db_path == &new_db && sidecars == std::slice::from_ref(&new_wal)
            ),
            "unexpected error for fresh-init orphan -wal: {err:?}"
        );
        assert!(
            !new_db.exists(),
            "fresh DB must never be created over orphan -wal"
        );
        assert_eq!(
            fs::read(&new_wal).expect("orphan -wal must be preserved intact"),
            orphan_wal_bytes
        );

        // 2. Direct `FoveaApp::open` must also reject creating a fresh DB over orphan -wal.
        let direct_err = match FoveaApp::open(&new_db) {
            Ok(_) => panic!("FoveaApp::open must block fresh DB creation over orphan -wal"),
            Err(err) => err,
        };
        assert!(matches!(direct_err, AppError::OrphanDatabaseSidecar { .. }));
        assert!(!new_db.exists());
        assert_eq!(
            fs::read(&new_wal).expect("orphan -wal must still be preserved intact"),
            orphan_wal_bytes
        );

        // 3. Direct `FoveaApp::open` with orphan `-shm` alone must also be blocked.
        let orphan_shm_bytes = b"stray-shm-from-another-db".to_vec();
        fs::remove_file(&new_wal).expect("remove test -wal");
        fs::write(&new_shm, &orphan_shm_bytes).expect("plant orphan -shm");
        let shm_err = match FoveaApp::open(&new_db) {
            Ok(_) => panic!("FoveaApp::open must block fresh DB creation over orphan -shm"),
            Err(err) => err,
        };
        assert!(matches!(
            shm_err,
            AppError::OrphanDatabaseSidecar { ref sidecars, .. } if sidecars == std::slice::from_ref(&new_shm)
        ));
        assert!(!new_db.exists());
        assert_eq!(
            fs::read(&new_shm).expect("orphan -shm must remain untouched"),
            orphan_shm_bytes
        );

        // 4. Non-regular entry (directory) occupying `-wal` must propagate InvalidDatabasePath
        //    rather than being swallowed as NotFound.
        fs::remove_file(&new_shm).expect("remove test -shm");
        fs::create_dir_all(&new_wal).expect("occupy -wal with a directory");
        let dir_err = probe_target_database_without_orphan_sidecars(&new_db)
            .expect_err("directory at -wal sidecar must not be treated as absent");
        assert!(
            matches!(dir_err, AppError::InvalidDatabasePath { ref path, .. } if path == &new_wal),
            "expected InvalidDatabasePath for -wal directory, got: {dir_err:?}"
        );
        assert!(!new_db.exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn blocks_pre_publish_migration_when_orphan_wal_appears_during_staging_and_cleans_staged_file()
    {
        let root = unique_test_dir("orphan-wal-pre-publish");
        let data_root = root.join("data-root");
        let legacy_db = legacy_database_path_from(&data_root);
        let new_db = data_root.join("Fovea").join(DATABASE_FILENAME);
        let new_wal = wal_sidecar_path(&new_db);
        let now = "2026-12-03T14:30:00.000Z";
        let orphan_wal_bytes = b"late-arriving-orphan-wal".to_vec();

        {
            let legacy = Storage::open(&legacy_db).expect("create legacy DB");
            insert_inbox_task(
                &legacy,
                &Uuid::new_v4().to_string(),
                "暂存期保护测试任务",
                "a0",
                now,
            );
        }

        let err = migrate_legacy_database_with_hooks(
            &new_db,
            &legacy_db,
            |staged_path| {
                assert!(
                    staged_path.is_file(),
                    "staged migration file should exist before pre-publish check"
                );
                fs::write(&new_wal, &orphan_wal_bytes)
                    .expect("inject orphan -wal during staging window");
            },
            |_| panic!("before_publish must not be reached when pre-publish orphan check fails"),
        )
        .expect_err("orphan -wal appearing before hard_link must abort publication");

        assert!(
            matches!(
                err,
                AppError::OrphanDatabaseSidecar { ref db_path, ref sidecars }
                    if db_path == &new_db && sidecars == std::slice::from_ref(&new_wal)
            ),
            "unexpected pre-publish orphan error: {err:?}"
        );
        assert!(
            !new_db.exists(),
            "new_db must not be published when orphan -wal appeared before hard_link"
        );
        assert_eq!(
            fs::read(&new_wal).expect("orphan -wal must remain untouched"),
            orphan_wal_bytes
        );
        assert!(
            legacy_db.is_file(),
            "legacy DB must remain intact as fallback"
        );
        assert_no_staged_temp_files(new_db.parent().expect("new DB parent dir"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn concurrent_publish_with_wal_sidecars_disambiguates_and_opens_cleanly() {
        let root = unique_test_dir("concurrent-wal-disambiguate");
        let now = "2026-12-03T15:00:00.000Z";

        // Part A: Direct disambiguation test — `new_db` is missing on the first probe, then
        // before sidecars are probed, another process publishes `new_db` and opens WAL mode
        // (leaving live `-wal` and `-shm` files on disk). Re-probing `new_db` must observe
        // `Ok(true)` instead of raising `OrphanDatabaseSidecar`.
        {
            let data_root = root.join("direct-probe");
            let new_db = data_root.join("Fovea").join(DATABASE_FILENAME);
            let winner_task_id = Uuid::new_v4().to_string();
            let mut winner_holder: Option<Storage> = None;

            let already_published =
                probe_target_database_without_orphan_sidecars_with_hook(&new_db, || {
                    let winner =
                        Storage::open(&new_db).expect("concurrent process creates and opens DB");
                    winner
                        .connection()
                        .execute_batch("PRAGMA wal_autocheckpoint = 0;")
                        .expect("keep WAL active for sidecar check");
                    insert_inbox_task(&winner, &winner_task_id, "并发进程刚发布的任务", "a0", now);
                    assert!(
                        wal_sidecar_path(&new_db).is_file(),
                        "concurrent process should have created active -wal sidecar"
                    );
                    winner_holder = Some(winner);
                })
                .expect("concurrently published DB with active WAL must not trigger orphan error");

            assert!(
                already_published,
                "disambiguation re-probe must recognize newly published main DB as existing"
            );

            // Second handle can immediately open the published DB and observe the winner's task.
            let app = FoveaApp::open(&new_db)
                .expect("second process should open concurrently published DB cleanly");
            assert_eq!(app.journal_mode(), "WAL");
            assert_eq!(app.counts().inbox_tasks, 1);

            drop(app);
            drop(winner_holder);
        }

        // Part B: Pre-publish staging race where Process A finishes publishing `new_db` and keeps
        // WAL sidecars active right before Process B's pre-publish check. Process B must yield
        // `Ok(false)`, clean up its own staged file, and allow normal opening of `new_db`.
        {
            let data_root = root.join("pre-publish-race");
            let legacy_db = legacy_database_path_from(&data_root);
            let new_db = data_root.join("Fovea").join(DATABASE_FILENAME);
            let winner_task_id = Uuid::new_v4().to_string();
            let mut winner_holder: Option<Storage> = None;

            {
                let legacy = Storage::open(&legacy_db).expect("create legacy DB");
                insert_inbox_task(
                    &legacy,
                    &Uuid::new_v4().to_string(),
                    "旧库原始待办",
                    "a0",
                    now,
                );
            }

            let published_by_b = migrate_legacy_database_with_hooks(
                &new_db,
                &legacy_db,
                |_staged_path| {
                    let won_by_a = migrate_legacy_database_if_needed(&new_db, &legacy_db)
                        .expect("winner A publishes cleanly");
                    assert!(won_by_a);
                    let winner = Storage::open(&new_db).expect("winner A opens WAL DB");
                    winner
                        .connection()
                        .execute_batch("PRAGMA wal_autocheckpoint = 0;")
                        .expect("keep winner WAL sidecar active");
                    insert_inbox_task(&winner, &winner_task_id, "胜出进程 WAL 活跃任务", "a1", now);
                    assert!(wal_sidecar_path(&new_db).is_file());
                    winner_holder = Some(winner);
                },
                |_| panic!("before_publish should not run after pre-publish check yields"),
            )
            .expect("losing process B must yield cleanly when winner A published with WAL");

            assert!(!published_by_b);
            assert_no_staged_temp_files(new_db.parent().expect("new DB parent dir"));

            let app = open_app_with_migration(&new_db, &legacy_db)
                .expect("process B opens winner A's published DB cleanly");
            assert_eq!(app.counts().inbox_tasks, 2);
            let winner_title: String = app
                .storage()
                .connection()
                .query_row(
                    "SELECT title FROM tasks WHERE id = ?1",
                    [&winner_task_id],
                    |row| row.get(0),
                )
                .expect("winner A task should be visible");
            assert_eq!(winner_title, "胜出进程 WAL 活跃任务");

            drop(app);
            drop(winner_holder);
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn opens_existing_database_with_wal_and_shm_sidecars_normally() {
        let root = unique_test_dir("existing-db-with-wal");
        let now = "2026-12-03T15:30:00.000Z";

        // 1. Active WAL database where `fovea.db`, `fovea.db-wal`, and `fovea.db-shm` all coexist
        //    while another connection holds the DB open.
        let active_data_root = root.join("active-wal");
        let active_db = active_data_root.join("Fovea").join(DATABASE_FILENAME);
        let active_task_id = Uuid::new_v4().to_string();
        let active_storage = Storage::open(&active_db).expect("create active WAL DB");
        active_storage
            .connection()
            .execute_batch("PRAGMA wal_autocheckpoint = 0;")
            .expect("disable autocheckpoint so WAL frames remain in -wal");
        insert_inbox_task(
            &active_storage,
            &active_task_id,
            "正常存在的 WAL 活跃任务",
            "a0",
            now,
        );
        let active_wal = wal_sidecar_path(&active_db);
        assert!(
            active_wal.is_file() && fs::metadata(&active_wal).expect("stat -wal").len() > 0,
            "test precondition: existing DB must have a non-empty -wal sidecar"
        );

        let app_active = open_app_for_data_root(&active_data_root, "windows")
            .expect("existing fovea.db + active fovea.db-wal/-shm must open normally");
        assert_eq!(app_active.journal_mode(), "WAL");
        assert_eq!(app_active.counts().inbox_tasks, 1);

        // 2. Snapshot `fovea.db` + uncheckpointed `fovea.db-wal` (closed on disk, no open handle)
        //    to verify normal recovery on startup is completely unaffected.
        let uncheckpointed_root = root.join("uncheckpointed-wal");
        let uncheckpointed_db = uncheckpointed_root.join("Fovea").join(DATABASE_FILENAME);
        fs::create_dir_all(uncheckpointed_db.parent().expect("parent dir"))
            .expect("create target dir");
        fs::copy(&active_db, &uncheckpointed_db).expect("copy main db");
        fs::copy(&active_wal, wal_sidecar_path(&uncheckpointed_db)).expect("copy -wal sidecar");

        drop(app_active);
        drop(active_storage);

        let app_recovered = open_app_for_data_root(&uncheckpointed_root, "windows")
            .expect("existing fovea.db + uncheckpointed fovea.db-wal must open and replay");
        assert_eq!(app_recovered.journal_mode(), "WAL");
        assert_eq!(app_recovered.counts().inbox_tasks, 1);
        let recovered_title: String = app_recovered
            .storage()
            .connection()
            .query_row(
                "SELECT title FROM tasks WHERE id = ?1",
                [&active_task_id],
                |row| row.get(0),
            )
            .expect("WAL row should be recovered cleanly");
        assert_eq!(recovered_title, "正常存在的 WAL 活跃任务");

        drop(app_recovered);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn desktop_wake_guard_fires_waker_at_deadline_and_shuts_down_cleanly() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Condvar, Mutex};
        use std::time::Duration;

        let woken = Arc::new(AtomicUsize::new(0));
        let woken_clone = Arc::clone(&woken);
        let waker = cpui::Waker::new(move || {
            woken_clone.fetch_add(1, Ordering::SeqCst);
        });

        let slot = Arc::new((
            Mutex::new(crate::app::WakeScheduleState {
                next_wakeup_at: Some(chrono::Utc::now() + chrono::TimeDelta::milliseconds(60)),
                waker: Some(waker),
                stopped: false,
            }),
            Condvar::new(),
        ));

        let guard = super::DesktopWakeGuard::start(Arc::clone(&slot));
        let start = std::time::Instant::now();
        while woken.load(Ordering::SeqCst) == 0 && start.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            woken.load(Ordering::SeqCst),
            1,
            "desktop wake guard must fire Waker once when deadline elapses"
        );
        drop(guard);
    }
}
