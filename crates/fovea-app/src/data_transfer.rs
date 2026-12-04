//! Toolbar entry point for JSON export (`F-70`), import-merge (`F-71`), and the status of the
//! daily automatic backups (`F-72`).
//!
//! This module owns everything about these features that is independent of
//! [`crate::FoveaApp`]'s state: the system file dialog descriptions, export file naming, the
//! Simplified Chinese result and error messages, and the popover panel. The SQLite work itself
//! lives in `fovea-core` (`Storage::export_json_to_file`, `Storage::import_json_from_file`,
//! `Storage::run_daily_backup`).

use std::path::{Path, PathBuf};

use chrono::{NaiveDate, NaiveDateTime};
use cpui::{FileDialog, IconName, Style, Ui};
use fovea_core::{CoreError, DAILY_BACKUP_RETENTION, ExportSummary, ImportReport};

use crate::outline::format_core_error;
use crate::theme::Palette;

/// [`Ui::show_file_dialog`] key of the "save export as" dialog.
pub(crate) const EXPORT_DIALOG_KEY: &str = "fovea-data-export";

/// [`Ui::show_file_dialog`] key of the "choose a file to import" dialog.
pub(crate) const IMPORT_DIALOG_KEY: &str = "fovea-data-import";

/// File extension (without the dot) of Fovea export files.
pub const EXPORT_FILE_EXTENSION: &str = "json";

const FILE_FILTER_NAME: &str = "Fovea 数据文件";

/// Interaction emitted by [`render_data_transfer_panel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DataPanelAction {
    Export,
    Import,
}

/// Which half of the feature produced a [`DataTransferNotice`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataTransferKind {
    Export,
    Import,
}

/// User-facing outcome of the most recent successful export or import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataTransferNotice {
    pub kind: DataTransferKind,
    /// Short headline, e.g. `导出完成`.
    pub title: String,
    /// One-sentence detail, e.g. how many records were merged.
    pub detail: String,
}

/// What the data panel shows about the daily automatic backups (`F-72`).
///
/// Cached by [`crate::FoveaApp`] after each backup attempt so rendering never touches the disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailyBackupStatus {
    /// Directory holding the `fovea-YYYY-MM-DD.db` snapshots.
    pub directory: PathBuf,
    /// Calendar day of the newest snapshot, if any exists.
    pub latest: Option<NaiveDate>,
    /// Number of snapshots currently kept.
    pub snapshot_count: usize,
}

impl DailyBackupStatus {
    /// One-line summary such as `最近一次：2026-12-04 · 共 3 份`.
    pub fn summary(&self) -> String {
        match self.latest {
            Some(latest) => format!(
                "最近一次：{} · 共 {} 份",
                latest.format("%Y-%m-%d"),
                self.snapshot_count
            ),
            None => "尚未生成备份".to_string(),
        }
    }
}

pub(crate) fn format_daily_backup_error(err: &CoreError) -> String {
    match err {
        CoreError::Io(io_err) => format!("自动备份失败：无法写入备份目录（{io_err}）。"),
        other => format!("自动备份失败：{}", format_core_error(other)),
    }
}

/// Default export file name for an export started at `now_local`, e.g.
/// `fovea-export-20261204-061500.json`.
pub fn default_export_file_name(now_local: NaiveDateTime) -> String {
    format!(
        "fovea-export-{}.{EXPORT_FILE_EXTENSION}",
        now_local.format("%Y%m%d-%H%M%S")
    )
}

pub(crate) fn export_file_dialog(now_local: NaiveDateTime) -> FileDialog {
    FileDialog::save_file()
        .title("导出 Fovea 数据")
        .file_name(default_export_file_name(now_local))
        .filter(FILE_FILTER_NAME, &[EXPORT_FILE_EXTENSION])
}

pub(crate) fn import_file_dialog() -> FileDialog {
    FileDialog::open_file()
        .title("选择要导入并合并的 Fovea 数据文件")
        .filter(FILE_FILTER_NAME, &[EXPORT_FILE_EXTENSION])
}

/// Resolves the path chosen in the save dialog into the file that will actually be written.
///
/// System save dialogs do not append an extension when the user types a bare name, so `.json` is
/// added here. The dialog only asked for permission to replace the name as typed; if the name
/// with the added extension is already taken, the export is refused instead of silently replacing
/// a file the user never confirmed.
pub fn resolve_export_destination(picked: &Path) -> Result<PathBuf, String> {
    if picked.file_name().is_none() {
        return Err("导出路径无效：请选择一个文件名。".to_string());
    }
    if picked.extension().is_some() {
        return Ok(picked.to_path_buf());
    }
    let mut with_extension = picked.as_os_str().to_os_string();
    with_extension.push(".");
    with_extension.push(EXPORT_FILE_EXTENSION);
    let destination = PathBuf::from(with_extension);
    match std::fs::symlink_metadata(&destination) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(destination),
        Ok(_) => Err(format!(
            "「{}」已存在。如需覆盖，请在保存对话框中直接选中该文件。",
            destination.display()
        )),
        Err(err) => Err(format!(
            "无法检查导出位置「{}」：{err}",
            destination.display()
        )),
    }
}

pub(crate) fn export_notice(summary: &ExportSummary) -> DataTransferNotice {
    DataTransferNotice {
        kind: DataTransferKind::Export,
        title: "导出完成".to_string(),
        detail: format!(
            "已将 {} 条记录导出到「{}」。",
            summary.record_count,
            summary.path.display()
        ),
    }
}

pub(crate) fn import_notice(report: &ImportReport) -> DataTransferNotice {
    let detail = if report.is_noop() {
        "文件内容与本地数据一致，没有需要合并的更改。".to_string()
    } else {
        let mut parts = vec![
            format!("新增 {} 条", report.total_inserted()),
            format!("更新 {} 条", report.total_updated()),
            format!("{} 条本地已是最新", report.total_unchanged()),
        ];
        let repairs = report.repairs.total();
        if repairs > 0 {
            parts.push(format!("修复 {repairs} 处失效引用"));
        }
        format!("{}。", parts.join("，"))
    };
    DataTransferNotice {
        kind: DataTransferKind::Import,
        title: "导入完成".to_string(),
        detail,
    }
}

pub(crate) fn format_export_error(err: &CoreError) -> String {
    match err {
        CoreError::Io(io_err) => format!("导出失败：无法写入文件（{io_err}）。"),
        other => format!("导出失败：{}", format_core_error(other)),
    }
}

pub(crate) fn format_import_error(err: &CoreError) -> String {
    match err {
        CoreError::Io(io_err) => format!("导入失败：无法读取文件（{io_err}）。本地数据未改动。"),
        CoreError::Serialization(detail) => {
            format!("导入失败：所选文件不是有效的 Fovea 导出文件（{detail}）。本地数据未改动。")
        }
        CoreError::Validation(msg) if msg.contains("is newer than supported version") => {
            "导入失败：该文件由更新版本的 Fovea 导出，请先升级本应用再导入。本地数据未改动。"
                .to_string()
        }
        CoreError::Validation(msg) => {
            format!("导入失败：文件内容无效（{msg}）。本地数据未改动。")
        }
        other => format!(
            "导入失败：{}。本地数据未改动。",
            format_core_error(other).trim_end_matches('。')
        ),
    }
}

/// Renders the "数据" toolbar popover: one export button, one import button, the outcome of the
/// most recent transfer in this session, and the daily backup status when backups are enabled.
pub(crate) fn render_data_transfer_panel(
    ui: &mut Ui<'_>,
    palette: &Palette,
    last_notice: Option<&DataTransferNotice>,
    backup_status: Option<&DailyBackupStatus>,
) -> Option<DataPanelAction> {
    let mut action = None;

    ui.column().w_fill().min_w(0).p(10).gap(10).children(|ui| {
        ui.row()
            .w_fill()
            .min_w(0)
            .gap(6)
            .items_center()
            .children(|ui| {
                ui.icon(IconName::Database)
                    .size(14)
                    .text_color(palette.toolbar_active_fg);
                ui.text("数据导入导出")
                    .w_fill()
                    .text_size(13)
                    .font_semibold()
                    .text_color(palette.text_primary)
                    .truncate();
            });

        ui.column().w_fill().min_w(0).gap(5).children(|ui| {
            if ui
                .button("导出为 JSON 文件…")
                .outline()
                .small()
                .icon(IconName::Download)
                .w_fill()
                .clicked()
            {
                action = Some(DataPanelAction::Export);
            }
            ui.text("把全部数据（含已删除记录）保存为一个 JSON 文件，可用于备份或迁移到另一台设备。")
                .w_fill()
                .text_size(11)
                .text_color(palette.text_secondary);
        });

        ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

        ui.column().w_fill().min_w(0).gap(5).children(|ui| {
            if ui
                .button("从 JSON 文件导入并合并…")
                .outline()
                .small()
                .icon(IconName::Upload)
                .w_fill()
                .clicked()
            {
                action = Some(DataPanelAction::Import);
            }
            ui.text("逐条比较修改时间，较新的一方生效；本地更新的内容会保留，不会清空现有数据。合并后无法撤销，建议先导出一份。")
                .w_fill()
                .text_size(11)
                .text_color(palette.text_secondary);
        });

        if let Some(notice) = last_notice {
            ui.column()
                .w_fill()
                .min_w(0)
                .px(8)
                .py(6)
                .gap(2)
                .bg(palette.inspector_pill_bg)
                .border(1, palette.inspector_border)
                .rounded(6)
                .children(|ui| {
                    ui.text(format!("上次操作：{}", notice.title))
                        .w_fill()
                        .text_size(11)
                        .font_semibold()
                        .text_color(palette.text_primary);
                    ui.text(&notice.detail)
                        .w_fill()
                        .text_size(11)
                        .text_color(palette.text_secondary);
                });
        }

        if let Some(status) = backup_status {
            ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

            ui.column().w_fill().min_w(0).gap(3).children(|ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .justify_between()
                    .items_center()
                    .gap(8)
                    .children(|ui| {
                        ui.text("自动备份")
                            .text_size(12)
                            .font_semibold()
                            .text_color(palette.text_primary);
                        ui.text(status.summary())
                            .text_size(11)
                            .font_medium()
                            .text_color(palette.toolbar_active_fg);
                    });
                ui.text(format!(
                    "每天首次打开或跨过午夜时自动备份一次，保留最近 {DAILY_BACKUP_RETENTION} 份。"
                ))
                .w_fill()
                .text_size(11)
                .text_color(palette.text_secondary);
                ui.text(format!("位置：{}", status.directory.display()))
                    .w_fill()
                    .text_size(11)
                    .text_color(palette.text_secondary);
            });
        }
    });

    action
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use chrono::NaiveDate;
    use fovea_core::{CoreError, CreateTaskInput, Storage};
    use uuid::Uuid;

    use super::{
        DailyBackupStatus, DataTransferKind, default_export_file_name, export_notice,
        format_daily_backup_error, format_export_error, format_import_error, import_notice,
        resolve_export_destination,
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("fovea-transfer-ui-{tag}-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir).expect("create isolated test temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn default_export_file_name_is_sortable_and_has_json_extension() {
        let now_local = NaiveDate::from_ymd_opt(2026, 12, 4)
            .unwrap()
            .and_hms_opt(6, 15, 9)
            .unwrap();
        assert_eq!(
            default_export_file_name(now_local),
            "fovea-export-20261204-061509.json"
        );
    }

    #[test]
    fn export_destination_keeps_an_explicit_extension_even_when_the_file_exists() {
        let dir = TempDir::new("explicit-ext");
        let existing = dir.path().join("backup.json");
        fs::write(&existing, "{}").unwrap();
        // The save dialog already asked before replacing a name typed in full.
        assert_eq!(resolve_export_destination(&existing), Ok(existing.clone()));

        let other = dir.path().join("backup.txt");
        assert_eq!(resolve_export_destination(&other), Ok(other.clone()));
    }

    #[test]
    fn export_destination_appends_json_to_a_bare_name() {
        let dir = TempDir::new("bare-name");
        let bare = dir.path().join("我的备份");
        assert_eq!(
            resolve_export_destination(&bare),
            Ok(dir.path().join("我的备份.json"))
        );
    }

    #[test]
    fn export_destination_refuses_to_replace_a_file_the_dialog_never_asked_about() {
        let dir = TempDir::new("unconfirmed-overwrite");
        let taken = dir.path().join("backup.json");
        fs::write(&taken, "precious").unwrap();

        let err = resolve_export_destination(&dir.path().join("backup"))
            .expect_err("appending .json must not silently target an existing file");
        assert!(err.contains("已存在"), "unexpected message: {err}");
        assert_eq!(fs::read_to_string(&taken).unwrap(), "precious");
    }

    #[test]
    fn export_destination_rejects_a_path_without_a_file_name() {
        assert!(resolve_export_destination(Path::new("")).is_err());
    }

    #[test]
    fn notices_summarize_real_export_and_import_results() {
        let dir = TempDir::new("notices");
        let file = dir.path().join("export.json");

        let mut source = Storage::open_in_memory().unwrap();
        source
            .create_task(CreateTaskInput {
                title: "买牛奶".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let summary = source.export_json_to_file(&file).unwrap();
        let exported = export_notice(&summary);
        assert_eq!(exported.kind, DataTransferKind::Export);
        assert_eq!(exported.title, "导出完成");
        assert!(
            exported
                .detail
                .contains(&format!("{} 条记录", summary.record_count)),
            "detail: {}",
            exported.detail
        );
        assert!(exported.detail.contains("export.json"));

        let mut target = Storage::open_in_memory().unwrap();
        let first = import_notice(&target.import_json_from_file(&file).unwrap());
        assert_eq!(first.kind, DataTransferKind::Import);
        assert_eq!(first.title, "导入完成");
        assert!(
            first.detail.contains("新增 1 条"),
            "detail: {}",
            first.detail
        );
        assert!(!first.detail.contains("修复"), "detail: {}", first.detail);

        let second = import_notice(&target.import_json_from_file(&file).unwrap());
        assert!(
            second.detail.contains("没有需要合并的更改"),
            "detail: {}",
            second.detail
        );
    }

    #[test]
    fn import_errors_are_explained_and_state_that_local_data_is_untouched() {
        let mut storage = Storage::open_in_memory().unwrap();

        let malformed = storage.import_json("not json").unwrap_err();
        assert!(matches!(malformed, CoreError::Serialization(_)));
        let msg = format_import_error(&malformed);
        assert!(msg.contains("不是有效的 Fovea 导出文件"), "msg: {msg}");
        assert!(msg.contains("本地数据未改动"), "msg: {msg}");

        let newer = storage
            .import_json(r#"{"schema_version": 9999, "exported_at": "2026-12-04T00:00:00.000Z"}"#)
            .unwrap_err();
        let msg = format_import_error(&newer);
        assert!(msg.contains("更新版本的 Fovea"), "msg: {msg}");

        let missing = storage
            .import_json_from_file(std::env::temp_dir().join(format!("{}.json", Uuid::new_v4())))
            .unwrap_err();
        let msg = format_import_error(&missing);
        assert!(msg.contains("无法读取文件"), "msg: {msg}");
    }

    #[test]
    fn daily_backup_status_and_errors_read_naturally() {
        let mut status = DailyBackupStatus {
            directory: PathBuf::from("backups"),
            latest: None,
            snapshot_count: 0,
        };
        assert_eq!(status.summary(), "尚未生成备份");

        status.latest = NaiveDate::from_ymd_opt(2026, 12, 4);
        status.snapshot_count = 3;
        assert_eq!(status.summary(), "最近一次：2026-12-04 · 共 3 份");

        let io_err = CoreError::Io(std::io::Error::other("disk full"));
        let msg = format_daily_backup_error(&io_err);
        assert!(msg.starts_with("自动备份失败"), "msg: {msg}");
        assert!(msg.contains("disk full"), "msg: {msg}");
    }

    #[test]
    fn export_io_errors_are_explained() {
        let dir = TempDir::new("export-io");
        // A directory already occupies the destination file name.
        let occupied = dir.path().join("taken.json");
        fs::create_dir_all(&occupied).unwrap();

        let storage = Storage::open_in_memory().unwrap();
        let err = storage.export_json_to_file(&occupied).unwrap_err();
        let msg = format_export_error(&err);
        assert!(msg.starts_with("导出失败"), "msg: {msg}");
    }
}
