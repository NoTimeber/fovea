//! Cross-platform local data directory resolution for Fovea's SQLite database.
//!
//! Platform conventions:
//! - Windows: `%APPDATA%\Fovea\fovea.db` (falling back to `%USERPROFILE%\AppData\Roaming\Fovea\fovea.db`)
//! - macOS: `~/Library/Application Support/Fovea/fovea.db`
//! - Linux / other Unix: `$XDG_DATA_HOME/fovea/fovea.db` (falling back to `~/.local/share/fovea/fovea.db`)

use std::ffi::OsString;
use std::path::PathBuf;

use crate::error::{AppError, AppResult};

/// Default SQLite database filename stored inside Fovea's local data directory.
pub const DATABASE_FILENAME: &str = "fovea.db";

/// Resolves the default platform-appropriate local data directory for Fovea.
pub fn default_data_dir() -> AppResult<PathBuf> {
    resolve_data_dir_for(std::env::consts::OS, |key| std::env::var_os(key))
}

/// Resolves the default SQLite database path for the current operating system.
pub fn default_database_path() -> AppResult<PathBuf> {
    resolve_database_path_for(std::env::consts::OS, |key| std::env::var_os(key))
}

/// Pure, testable helper that resolves Fovea's local data directory for `target_os` using an
/// injected environment lookup function.
pub(crate) fn resolve_data_dir_for<F>(target_os: &str, mut env_var: F) -> AppResult<PathBuf>
where
    F: FnMut(&str) -> Option<OsString>,
{
    match target_os {
        "windows" => resolve_windows_data_dir(&mut env_var),
        "macos" => resolve_macos_data_dir(&mut env_var),
        _ => resolve_unix_data_dir(&mut env_var),
    }
}

/// Pure, testable helper that resolves the database path for `target_os` using an
/// injected environment lookup function (avoiding unsafe process-global env mutation in tests).
pub(crate) fn resolve_database_path_for<F>(target_os: &str, env_var: F) -> AppResult<PathBuf>
where
    F: FnMut(&str) -> Option<OsString>,
{
    Ok(resolve_data_dir_for(target_os, env_var)?.join(DATABASE_FILENAME))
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

fn resolve_windows_data_dir<F>(env_var: &mut F) -> AppResult<PathBuf>
where
    F: FnMut(&str) -> Option<OsString>,
{
    if let Some(appdata) = non_empty_path(env_var, "APPDATA") {
        return Ok(appdata.join("Fovea"));
    }
    if let Some(user_profile) = non_empty_path(env_var, "USERPROFILE") {
        return Ok(user_profile.join("AppData").join("Roaming").join("Fovea"));
    }
    Err(AppError::DataDirUnavailable(
        "Windows 环境变量 APPDATA 与 USERPROFILE 均未设置".to_string(),
    ))
}

fn resolve_macos_data_dir<F>(env_var: &mut F) -> AppResult<PathBuf>
where
    F: FnMut(&str) -> Option<OsString>,
{
    if let Some(home) = non_empty_path(env_var, "HOME") {
        return Ok(home
            .join("Library")
            .join("Application Support")
            .join("Fovea"));
    }
    Err(AppError::DataDirUnavailable(
        "macOS 环境变量 HOME 未设置".to_string(),
    ))
}

fn resolve_unix_data_dir<F>(env_var: &mut F) -> AppResult<PathBuf>
where
    F: FnMut(&str) -> Option<OsString>,
{
    if let Some(xdg_data_home) = non_empty_path(env_var, "XDG_DATA_HOME") {
        return Ok(xdg_data_home.join("fovea"));
    }
    if let Some(home) = non_empty_path(env_var, "HOME") {
        return Ok(home.join(".local").join("share").join("fovea"));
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

    use super::{DATABASE_FILENAME, resolve_database_path_for};
    use crate::error::AppError;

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
        }
    }
}
