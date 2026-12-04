//! Cross-platform local data directory resolution for Fovea's SQLite database.
//!
//! Platform conventions:
//! - Windows: `%APPDATA%\Fovea\fovea.db` (falling back to `%USERPROFILE%\AppData\Roaming\Fovea\fovea.db`)
//! - macOS: `~/Library/Application Support/Fovea/fovea.db`
//! - Linux / other Unix: `$XDG_DATA_HOME/fovea/fovea.db` (falling back to `~/.local/share/fovea/fovea.db`)

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::error::{AppError, AppResult};

/// Default SQLite database filename stored inside Fovea's local data directory.
pub const DATABASE_FILENAME: &str = "fovea.db";

/// Directory next to the database that holds the daily automatic backups (`F-72`).
pub const BACKUP_DIR_NAME: &str = "backups";

/// Resolves the daily backup directory for the database at `db_path`
/// (`<data_dir>/backups`), or `None` when `db_path` has no parent directory.
pub fn backup_dir_for_database(db_path: impl AsRef<Path>) -> Option<PathBuf> {
    db_path
        .as_ref()
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(|parent| parent.join(BACKUP_DIR_NAME))
}

/// Legacy Tauri v2 application identifier directory (`<data_root>/app.fovea.desktop`).
pub const LEGACY_DATA_DIR_NAME: &str = "app.fovea.desktop";

/// Resolves the legacy Tauri SQLite database path (`<base>/app.fovea.desktop/fovea.db`)
/// from a platform data root directory.
pub fn legacy_database_path_from(data_root: impl AsRef<Path>) -> PathBuf {
    data_root
        .as_ref()
        .join(LEGACY_DATA_DIR_NAME)
        .join(DATABASE_FILENAME)
}

/// Resolves the default platform-appropriate local data directory for Fovea.
pub fn default_data_dir() -> AppResult<PathBuf> {
    resolve_data_dir_for(std::env::consts::OS, |key| std::env::var_os(key))
}

/// Resolves the default SQLite database path for the current operating system.
pub fn default_database_path() -> AppResult<PathBuf> {
    resolve_database_path_for(std::env::consts::OS, |key| std::env::var_os(key))
}

/// Resolves the legacy (`app.fovea.desktop/fovea.db`) SQLite database path for the current
/// operating system.
pub fn default_legacy_database_path() -> AppResult<PathBuf> {
    resolve_legacy_database_path_for(std::env::consts::OS, |key| std::env::var_os(key))
}

/// Resolves both the current and legacy SQLite database paths from a single data-root lookup.
pub(crate) fn default_database_paths() -> AppResult<(PathBuf, PathBuf)> {
    resolve_database_paths_for(std::env::consts::OS, |key| std::env::var_os(key))
}

/// Returns the platform-specific application directory name under the platform data root.
pub(crate) fn app_data_dir_name(target_os: &str) -> &'static str {
    match target_os {
        "windows" | "macos" => "Fovea",
        _ => "fovea",
    }
}

/// Pure, testable helper that resolves the parent platform data root directory for `target_os`
/// using an injected environment lookup function.
pub(crate) fn resolve_data_root_for<F>(target_os: &str, mut env_var: F) -> AppResult<PathBuf>
where
    F: FnMut(&str) -> Option<OsString>,
{
    match target_os {
        "windows" => resolve_windows_data_root(&mut env_var),
        "macos" => resolve_macos_data_root(&mut env_var),
        _ => resolve_unix_data_root(&mut env_var),
    }
}

/// Pure, testable helper that resolves Fovea's local data directory for `target_os` using an
/// injected environment lookup function.
pub(crate) fn resolve_data_dir_for<F>(target_os: &str, env_var: F) -> AppResult<PathBuf>
where
    F: FnMut(&str) -> Option<OsString>,
{
    Ok(resolve_data_root_for(target_os, env_var)?.join(app_data_dir_name(target_os)))
}

/// Pure, testable helper that resolves the database path for `target_os` using an
/// injected environment lookup function (avoiding unsafe process-global env mutation in tests).
pub(crate) fn resolve_database_path_for<F>(target_os: &str, env_var: F) -> AppResult<PathBuf>
where
    F: FnMut(&str) -> Option<OsString>,
{
    Ok(resolve_data_dir_for(target_os, env_var)?.join(DATABASE_FILENAME))
}

/// Pure, testable helper that resolves the legacy (`app.fovea.desktop/fovea.db`) database path
/// for `target_os` using an injected environment lookup function.
pub(crate) fn resolve_legacy_database_path_for<F>(target_os: &str, env_var: F) -> AppResult<PathBuf>
where
    F: FnMut(&str) -> Option<OsString>,
{
    Ok(legacy_database_path_from(resolve_data_root_for(
        target_os, env_var,
    )?))
}

/// Pure, testable helper that resolves `(current_db_path, legacy_db_path)` from a single
/// data-root lookup.
pub(crate) fn resolve_database_paths_for<F>(
    target_os: &str,
    env_var: F,
) -> AppResult<(PathBuf, PathBuf)>
where
    F: FnMut(&str) -> Option<OsString>,
{
    let data_root = resolve_data_root_for(target_os, env_var)?;
    let current = data_root
        .join(app_data_dir_name(target_os))
        .join(DATABASE_FILENAME);
    let legacy = legacy_database_path_from(&data_root);
    Ok((current, legacy))
}

fn non_empty_path<F>(env_var: &mut F, key: &str) -> Option<PathBuf>
where
    F: FnMut(&str) -> Option<OsString>,
{
    let raw = env_var(key)?;
    if raw.is_empty() {
        return None;
    }
    if let Some(text) = raw.to_str()
        && text.trim().is_empty()
    {
        return None;
    }
    Some(PathBuf::from(raw))
}

fn resolve_windows_data_root<F>(env_var: &mut F) -> AppResult<PathBuf>
where
    F: FnMut(&str) -> Option<OsString>,
{
    if let Some(appdata) = non_empty_path(env_var, "APPDATA") {
        return Ok(appdata);
    }
    if let Some(user_profile) = non_empty_path(env_var, "USERPROFILE") {
        return Ok(user_profile.join("AppData").join("Roaming"));
    }
    Err(AppError::DataDirUnavailable(
        "Windows 环境变量 APPDATA 与 USERPROFILE 均未设置".to_string(),
    ))
}

fn resolve_macos_data_root<F>(env_var: &mut F) -> AppResult<PathBuf>
where
    F: FnMut(&str) -> Option<OsString>,
{
    if let Some(home) = non_empty_path(env_var, "HOME") {
        return Ok(home.join("Library").join("Application Support"));
    }
    Err(AppError::DataDirUnavailable(
        "macOS 环境变量 HOME 未设置".to_string(),
    ))
}

fn resolve_unix_data_root<F>(env_var: &mut F) -> AppResult<PathBuf>
where
    F: FnMut(&str) -> Option<OsString>,
{
    if let Some(xdg_data_home) = non_empty_path(env_var, "XDG_DATA_HOME") {
        return Ok(xdg_data_home);
    }
    if let Some(home) = non_empty_path(env_var, "HOME") {
        return Ok(home.join(".local").join("share"));
    }
    Err(AppError::DataDirUnavailable(
        "环境变量 XDG_DATA_HOME 与 HOME 均未设置".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::path::PathBuf;

    use super::{
        DATABASE_FILENAME, LEGACY_DATA_DIR_NAME, legacy_database_path_from,
        resolve_database_path_for, resolve_database_paths_for, resolve_legacy_database_path_for,
    };
    use crate::error::AppError;

    #[test]
    fn backup_dir_sits_next_to_the_database() {
        use std::path::Path;

        use super::{BACKUP_DIR_NAME, backup_dir_for_database};

        let db = Path::new("data").join("Fovea").join(DATABASE_FILENAME);
        assert_eq!(
            backup_dir_for_database(&db),
            Some(Path::new("data").join("Fovea").join(BACKUP_DIR_NAME))
        );
        assert_eq!(backup_dir_for_database(DATABASE_FILENAME), None);
        assert_eq!(backup_dir_for_database(""), None);
    }

    fn map_env(pairs: &[(&str, &str)]) -> impl FnMut(&str) -> Option<OsString> {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), OsString::from(v)))
            .collect();
        move |key| map.get(key).cloned()
    }

    #[test]
    fn resolves_windows_path_from_appdata_and_userprofile_fallback() {
        let primary = resolve_database_path_for(
            "windows",
            map_env(&[("APPDATA", r"C:\Users\Alice\AppData\Roaming")]),
        )
        .expect("Windows APPDATA path should resolve");
        assert_eq!(
            primary,
            PathBuf::from(r"C:\Users\Alice\AppData\Roaming")
                .join("Fovea")
                .join(DATABASE_FILENAME)
        );

        let fallback = resolve_database_path_for(
            "windows",
            map_env(&[("APPDATA", "   "), ("USERPROFILE", r"C:\Users\Alice")]),
        )
        .expect("Windows USERPROFILE fallback should resolve");
        assert_eq!(
            fallback,
            PathBuf::from(r"C:\Users\Alice")
                .join("AppData")
                .join("Roaming")
                .join("Fovea")
                .join(DATABASE_FILENAME)
        );
    }

    #[test]
    fn resolves_macos_path_from_home() {
        let path = resolve_database_path_for("macos", map_env(&[("HOME", "/Users/alice")]))
            .expect("macOS HOME path should resolve");
        assert_eq!(
            path,
            PathBuf::from("/Users/alice")
                .join("Library")
                .join("Application Support")
                .join("Fovea")
                .join(DATABASE_FILENAME)
        );
    }

    #[test]
    fn resolves_linux_path_from_xdg_or_home_fallback() {
        let xdg = resolve_database_path_for(
            "linux",
            map_env(&[
                ("XDG_DATA_HOME", "/var/lib/alice-data"),
                ("HOME", "/home/alice"),
            ]),
        )
        .expect("Linux XDG_DATA_HOME path should resolve");
        assert_eq!(
            xdg,
            PathBuf::from("/var/lib/alice-data")
                .join("fovea")
                .join(DATABASE_FILENAME)
        );

        let fallback = resolve_database_path_for(
            "linux",
            map_env(&[("XDG_DATA_HOME", ""), ("HOME", "/home/alice")]),
        )
        .expect("Linux HOME fallback should resolve");
        assert_eq!(
            fallback,
            PathBuf::from("/home/alice")
                .join(".local")
                .join("share")
                .join("fovea")
                .join(DATABASE_FILENAME)
        );
    }

    #[test]
    fn returns_error_when_required_environment_variables_are_missing() {
        for os in ["windows", "macos", "linux"] {
            let err = resolve_database_path_for(os, map_env(&[]))
                .expect_err("missing env vars should return DataDirUnavailable");
            assert!(
                matches!(err, AppError::DataDirUnavailable(_)),
                "unexpected error variant for {os}: {err:?}"
            );
            let legacy_err = resolve_legacy_database_path_for(os, map_env(&[]))
                .expect_err("missing env vars should return DataDirUnavailable for legacy path");
            assert!(
                matches!(legacy_err, AppError::DataDirUnavailable(_)),
                "unexpected legacy error variant for {os}: {legacy_err:?}"
            );
        }
    }

    #[test]
    fn resolves_legacy_database_paths_across_platforms() {
        assert_eq!(
            legacy_database_path_from(r"C:\Users\Alice\AppData\Roaming"),
            PathBuf::from(r"C:\Users\Alice\AppData\Roaming")
                .join(LEGACY_DATA_DIR_NAME)
                .join(DATABASE_FILENAME)
        );

        let (win_current, win_legacy) = resolve_database_paths_for(
            "windows",
            map_env(&[("APPDATA", r"C:\Users\Alice\AppData\Roaming")]),
        )
        .expect("Windows paths should resolve");
        assert_eq!(
            win_current,
            PathBuf::from(r"C:\Users\Alice\AppData\Roaming")
                .join("Fovea")
                .join(DATABASE_FILENAME)
        );
        assert_eq!(
            win_legacy,
            PathBuf::from(r"C:\Users\Alice\AppData\Roaming")
                .join(LEGACY_DATA_DIR_NAME)
                .join(DATABASE_FILENAME)
        );

        let mac_legacy =
            resolve_legacy_database_path_for("macos", map_env(&[("HOME", "/Users/alice")]))
                .expect("macOS legacy path should resolve");
        assert_eq!(
            mac_legacy,
            PathBuf::from("/Users/alice")
                .join("Library")
                .join("Application Support")
                .join(LEGACY_DATA_DIR_NAME)
                .join(DATABASE_FILENAME)
        );

        let linux_legacy = resolve_legacy_database_path_for(
            "linux",
            map_env(&[("XDG_DATA_HOME", "/var/lib/alice-data")]),
        )
        .expect("Linux legacy path should resolve");
        assert_eq!(
            linux_legacy,
            PathBuf::from("/var/lib/alice-data")
                .join(LEGACY_DATA_DIR_NAME)
                .join(DATABASE_FILENAME)
        );
    }
}
