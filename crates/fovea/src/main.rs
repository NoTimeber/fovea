//! Thin executable entry point for Fovea.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use chrono::{Local, SecondsFormat};

const STARTUP_LOG_FILENAME: &str = "startup-error.log";
const FALLBACK_STARTUP_LOG_FILENAME: &str = "fovea-startup-error.log";

#[cfg(any(windows, test))]
const STARTUP_ERROR_DIALOG_TITLE: &str = "Fovea 启动失败";

fn main() -> ExitCode {
    if let Err(err) = fovea_app::run() {
        report_startup_failure(&err.to_string());
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// Resolves the target diagnostic log file path for startup failures.
///
/// Prefers `<data_dir>/startup-error.log` when the platform application data directory
/// is available and non-empty, falling back to `<temp_dir>/fovea-startup-error.log`.
fn resolve_startup_log_path(data_dir: Option<&Path>, temp_dir: &Path) -> PathBuf {
    match data_dir.filter(|dir| !dir.as_os_str().is_empty()) {
        Some(dir) => dir.join(STARTUP_LOG_FILENAME),
        None => temp_dir.join(FALLBACK_STARTUP_LOG_FILENAME),
    }
}

fn format_startup_log_entry(timestamp: &str, error_detail: &str) -> String {
    format!(
        "[{timestamp}] Fovea v{} 启动失败：{error_detail}\n",
        env!("CARGO_PKG_VERSION")
    )
}

#[cfg(any(windows, test))]
fn format_startup_dialog_message(error_detail: &str, log_path: Option<&Path>) -> String {
    match log_path {
        Some(path) => format!(
            "Fovea 无法正常启动，初始化本地数据或界面引擎时发生错误：\n\n\
             {error_detail}\n\n\
             详细诊断日志已写入：\n{}",
            path.display()
        ),
        None => format!(
            "Fovea 无法正常启动，初始化本地数据或界面引擎时发生错误：\n\n\
             {error_detail}\n\n\
             （未能写入诊断日志文件，请检查本地磁盘权限或临时目录状态。）"
        ),
    }
}

fn append_log_entry(path: &Path, entry: &str) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(entry.as_bytes())?;
    file.flush()
}

fn persist_startup_error_to(
    data_dir: Option<&Path>,
    temp_dir: &Path,
    timestamp: &str,
    error_detail: &str,
) -> Option<PathBuf> {
    let entry = format_startup_log_entry(timestamp, error_detail);
    let primary = resolve_startup_log_path(data_dir, temp_dir);
    if append_log_entry(&primary, &entry).is_ok() {
        return Some(primary);
    }

    if data_dir.is_some_and(|dir| !dir.as_os_str().is_empty()) {
        let fallback = resolve_startup_log_path(None, temp_dir);
        if append_log_entry(&fallback, &entry).is_ok() {
            return Some(fallback);
        }
    }

    None
}

fn write_startup_stderr(writer: &mut impl Write, error_detail: &str, log_path: Option<&Path>) {
    let _ = match log_path {
        Some(path) => writeln!(
            writer,
            "Fovea 启动失败：{error_detail}\n诊断日志已写入：{}",
            path.display()
        ),
        None => writeln!(writer, "Fovea 启动失败：{error_detail}"),
    };
}

fn report_startup_failure(error_detail: &str) {
    let timestamp = Local::now().to_rfc3339_opts(SecondsFormat::Secs, false);
    let data_dir = fovea_app::default_data_dir().ok();
    let temp_dir = std::env::temp_dir();
    let log_path =
        persist_startup_error_to(data_dir.as_deref(), &temp_dir, &timestamp, error_detail);

    // Ignore broken-pipe or missing-console stderr write errors so release builds
    // (`panic = "abort"`) never abort before showing the Windows error dialog.
    write_startup_stderr(&mut io::stderr(), error_detail, log_path.as_deref());

    #[cfg(windows)]
    {
        let dialog_body = format_startup_dialog_message(error_detail, log_path.as_deref());
        show_startup_error_dialog(STARTUP_ERROR_DIALOG_TITLE, &dialog_body);
    }
}

#[cfg(windows)]
fn to_wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16()
        .map(|unit| if unit == 0 { u16::from(b' ') } else { unit })
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn show_startup_error_dialog(title: &str, message: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};

    let wide_title = to_wide_null(title);
    let wide_message = to_wide_null(message);
    // SAFETY: `wide_message` and `wide_title` are valid NUL-terminated UTF-16 buffers that
    // remain alive for the entire synchronous `MessageBoxW` call, and a null owner HWND
    // displays a standalone top-level error dialog.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            wide_message.as_ptr(),
            wide_title.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::{self, Write};
    use std::path::{Path, PathBuf};

    use uuid::Uuid;

    use super::{
        FALLBACK_STARTUP_LOG_FILENAME, STARTUP_ERROR_DIALOG_TITLE, STARTUP_LOG_FILENAME,
        format_startup_dialog_message, persist_startup_error_to, resolve_startup_log_path,
        write_startup_stderr,
    };

    fn unique_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fovea-{tag}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create isolated test temp dir");
        dir
    }

    #[test]
    fn resolve_startup_log_path_prefers_data_dir_and_falls_back_to_temp_dir() {
        let temp_dir = Path::new("/tmp/fovea-test-temp");
        let data_dir = Path::new("/data/Fovea");

        assert_eq!(
            resolve_startup_log_path(Some(data_dir), temp_dir),
            data_dir.join(STARTUP_LOG_FILENAME)
        );
        assert_eq!(
            resolve_startup_log_path(Some(Path::new("")), temp_dir),
            temp_dir.join(FALLBACK_STARTUP_LOG_FILENAME)
        );
        assert_eq!(
            resolve_startup_log_path(None, temp_dir),
            temp_dir.join(FALLBACK_STARTUP_LOG_FILENAME)
        );
    }

    #[test]
    fn persist_startup_error_writes_timestamped_log_and_falls_back_when_data_dir_unwritable() {
        let root = unique_test_dir("startup-log");
        let data_dir = root.join("app-data");
        let fallback_temp = root.join("temp");
        fs::create_dir_all(&fallback_temp).expect("create fallback temp dir");

        // 1. Primary path inside app data directory receives timestamped error log entries.
        let written = persist_startup_error_to(
            Some(&data_dir),
            &fallback_temp,
            "2026-12-03T17:15:00+08:00",
            "无法打开本地 SQLite 数据库",
        )
        .expect("startup error should write to primary data dir");
        assert_eq!(written, data_dir.join(STARTUP_LOG_FILENAME));

        let content = fs::read_to_string(&written).expect("read written startup error log");
        assert!(content.contains("[2026-12-03T17:15:00+08:00]"));
        assert!(content.contains("无法打开本地 SQLite 数据库"));

        // 2. When data_dir is unavailable (None), falls back to temp_dir/fovea-startup-error.log.
        let fallback_written = persist_startup_error_to(
            None,
            &fallback_temp,
            "2026-12-03T17:16:00+08:00",
            "无法解析本地应用数据目录",
        )
        .expect("startup error should fall back to temp dir");
        assert_eq!(
            fallback_written,
            fallback_temp.join(FALLBACK_STARTUP_LOG_FILENAME)
        );
        let fallback_content =
            fs::read_to_string(&fallback_written).expect("read fallback startup error log");
        assert!(fallback_content.contains("[2026-12-03T17:16:00+08:00]"));
        assert!(fallback_content.contains("无法解析本地应用数据目录"));

        // 3. When data_dir is blocked by a regular file, falls back to temp_dir instead of losing the log.
        let blocked_data_dir = root.join("blocked-by-file");
        fs::write(&blocked_data_dir, b"not a directory").expect("create blocking file");
        let recovered_written = persist_startup_error_to(
            Some(&blocked_data_dir),
            &fallback_temp,
            "2026-12-03T17:17:00+08:00",
            "数据库迁移失败",
        )
        .expect("unwritable data dir should gracefully fall back to temp dir");
        assert_eq!(
            recovered_written,
            fallback_temp.join(FALLBACK_STARTUP_LOG_FILENAME)
        );
        let appended_content =
            fs::read_to_string(&recovered_written).expect("read appended fallback log");
        assert!(appended_content.contains("无法解析本地应用数据目录"));
        assert!(appended_content.contains("数据库迁移失败"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn format_startup_dialog_message_includes_error_reason_and_log_path() {
        assert_eq!(STARTUP_ERROR_DIALOG_TITLE, "Fovea 启动失败");

        let log_path = Path::new(r"C:\Users\Alice\AppData\Roaming\Fovea\startup-error.log");
        let with_log = format_startup_dialog_message("数据库文件已损坏", Some(log_path));
        assert!(with_log.contains("数据库文件已损坏"));
        assert!(with_log.contains(&log_path.display().to_string()));

        let without_log = format_startup_dialog_message("磁盘空间不足", None);
        assert!(without_log.contains("磁盘空间不足"));
        assert!(without_log.contains("未能写入诊断日志文件"));
    }

    #[test]
    fn write_startup_stderr_ignores_broken_pipe_without_panicking() {
        struct BrokenPipeWriter;

        impl Write for BrokenPipeWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"))
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"))
            }
        }

        let log_path = Path::new(r"C:\Users\Alice\AppData\Roaming\Fovea\startup-error.log");
        let mut broken = BrokenPipeWriter;
        write_startup_stderr(&mut broken, "数据库初始化失败", Some(log_path));
        write_startup_stderr(&mut broken, "数据库初始化失败", None);

        let mut buf = Vec::new();
        write_startup_stderr(&mut buf, "数据库初始化失败", Some(log_path));
        let rendered = String::from_utf8(buf).expect("stderr output should be valid UTF-8");
        assert!(rendered.contains("数据库初始化失败"));
        assert!(rendered.contains(&log_path.display().to_string()));
    }

    #[cfg(windows)]
    #[test]
    fn to_wide_null_encodes_chinese_and_sanitizes_embedded_nuls() {
        let wide = super::to_wide_null("Fovea\0启动失败");
        assert_eq!(wide.last().copied(), Some(0));
        let inner = &wide[..wide.len() - 1];
        assert!(
            !inner.contains(&0),
            "embedded NULs must be sanitized before passing to Win32 API"
        );
        let decoded = String::from_utf16(inner).expect("valid UTF-16 output");
        assert_eq!(decoded, "Fovea 启动失败");
    }
}
