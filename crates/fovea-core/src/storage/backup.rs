//! Daily rotating local backups (`F-72`).
//!
//! One snapshot per local calendar day is written with [`Storage::backup_to`] (SQLite's online
//! Backup API, safe while the WAL database is in use) as `fovea-YYYY-MM-DD.db` inside a backup
//! directory, and only the most recent [`DAILY_BACKUP_RETENTION`] snapshots are kept.
//!
//! Pruning is deliberately narrow: it only ever deletes regular files whose name is exactly a
//! daily backup name with a valid date. Anything else in the directory is left alone.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::NaiveDate;

use crate::error::{CoreError, CoreResult};
use crate::storage::Storage;

/// Number of daily snapshots kept by default (`F-72`: "保留最近 7 份").
pub const DAILY_BACKUP_RETENTION: usize = 7;

const DAILY_BACKUP_PREFIX: &str = "fovea-";
const DAILY_BACKUP_SUFFIX: &str = ".db";
const DAILY_BACKUP_DATE_FORMAT: &str = "%Y-%m-%d";

/// A daily snapshot found in a backup directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailyBackupFile {
    /// Local calendar day the snapshot was taken on, parsed from the file name.
    pub date: NaiveDate,
    pub path: PathBuf,
}

/// Outcome of [`Storage::run_daily_backup`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailyBackupReport {
    /// Local calendar day the report is about.
    pub date: NaiveDate,
    /// Snapshot file for `date`.
    pub path: PathBuf,
    /// `true` when this call wrote the snapshot; `false` when the day already had one.
    pub created: bool,
    /// Older snapshots deleted to honour the retention limit.
    pub pruned: Vec<PathBuf>,
    /// Older snapshots that should have been deleted but could not be (e.g. open elsewhere).
    /// They are retried on the next run.
    pub prune_failed: Vec<PathBuf>,
}

/// File name of the daily snapshot for `date`, e.g. `fovea-2026-12-04.db`.
pub fn daily_backup_file_name(date: NaiveDate) -> String {
    format!(
        "{DAILY_BACKUP_PREFIX}{}{DAILY_BACKUP_SUFFIX}",
        date.format(DAILY_BACKUP_DATE_FORMAT)
    )
}

/// Parses the calendar day out of a daily snapshot file name.
///
/// Returns `None` for anything that is not exactly `fovea-YYYY-MM-DD.db` with a real date, so
/// unrelated files (including the live `fovea.db`) never qualify for pruning.
pub fn parse_daily_backup_date(file_name: &str) -> Option<NaiveDate> {
    let date_part = file_name
        .strip_prefix(DAILY_BACKUP_PREFIX)?
        .strip_suffix(DAILY_BACKUP_SUFFIX)?;
    // `parse_from_str` tolerates missing zero padding; require the canonical 10-character form.
    if date_part.len() != 10 {
        return None;
    }
    let date = NaiveDate::parse_from_str(date_part, DAILY_BACKUP_DATE_FORMAT).ok()?;
    (daily_backup_file_name(date) == file_name).then_some(date)
}

/// Lists the daily snapshots in `backup_dir`, newest first.
///
/// A missing directory yields an empty list. Directories, symlinks, and files with any other
/// name are ignored.
pub fn list_daily_backups(backup_dir: impl AsRef<Path>) -> CoreResult<Vec<DailyBackupFile>> {
    let entries = match fs::read_dir(backup_dir.as_ref()) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };

    let mut backups = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Some(date) = entry.file_name().to_str().and_then(parse_daily_backup_date) else {
            continue;
        };
        // `DirEntry::file_type` does not follow symlinks.
        if entry.file_type()?.is_file() {
            backups.push(DailyBackupFile {
                date,
                path: entry.path(),
            });
        }
    }
    backups.sort_by_key(|backup| std::cmp::Reverse(backup.date));
    Ok(backups)
}

impl Storage {
    /// Ensures `backup_dir` holds a snapshot for the local calendar day `today`, then deletes
    /// daily snapshots beyond the newest `retention` (`F-72`).
    ///
    /// The snapshot is taken with [`Storage::backup_to`], so it is consistent even while the WAL
    /// database is being written, and it appears in `backup_dir` atomically. A day that already
    /// has a snapshot is left untouched: the first backup of the day is the one that is kept.
    ///
    /// Today's snapshot is never pruned, even when the clock moved backwards and newer-dated
    /// snapshots exist. A snapshot that cannot be deleted does not fail the call; it is reported
    /// in [`DailyBackupReport::prune_failed`] and retried next time.
    pub fn run_daily_backup(
        &self,
        backup_dir: impl AsRef<Path>,
        today: NaiveDate,
        retention: usize,
    ) -> CoreResult<DailyBackupReport> {
        if retention == 0 {
            return Err(CoreError::Validation(
                "daily backup retention must be at least 1".to_string(),
            ));
        }
        let backup_dir = backup_dir.as_ref();
        if backup_dir.as_os_str().is_empty() {
            return Err(CoreError::Validation(
                "daily backup directory must not be empty".to_string(),
            ));
        }

        let path = backup_dir.join(daily_backup_file_name(today));
        let created = match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => false,
            Ok(_) => {
                return Err(CoreError::Storage(format!(
                    "daily backup path '{}' is occupied by something that is not a regular file",
                    path.display()
                )));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                self.backup_to(&path)?;
                true
            }
            Err(err) => return Err(err.into()),
        };

        let mut pruned = Vec::new();
        let mut prune_failed = Vec::new();
        let older = list_daily_backups(backup_dir)?
            .into_iter()
            .filter(|backup| backup.date != today)
            .skip(retention - 1);
        for backup in older {
            match fs::remove_file(&backup.path) {
                Ok(()) => pruned.push(backup.path),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(_) => prune_failed.push(backup.path),
            }
        }

        Ok(DailyBackupReport {
            date: today,
            path,
            created,
            pruned,
            prune_failed,
        })
    }
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;

    use super::{daily_backup_file_name, parse_daily_backup_date};

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn file_name_round_trips_through_the_parser() {
        let day = date(2026, 12, 4);
        assert_eq!(daily_backup_file_name(day), "fovea-2026-12-04.db");
        assert_eq!(parse_daily_backup_date("fovea-2026-12-04.db"), Some(day));
        assert_eq!(
            parse_daily_backup_date("fovea-2028-02-29.db"),
            Some(date(2028, 2, 29))
        );
    }

    #[test]
    fn parser_rejects_everything_that_is_not_exactly_a_daily_backup_name() {
        for name in [
            "fovea.db",
            "fovea-.db",
            "fovea-2026-12-04.db-wal",
            "fovea-2026-12-04.db.bak",
            "fovea-2026-12-04.sqlite",
            "Fovea-2026-12-04.db",
            "xfovea-2026-12-04.db",
            "fovea-2026-12-4.db",
            "fovea-2026-2-04.db",
            "fovea-2026-13-01.db",
            "fovea-2027-02-29.db",
            "fovea-2026-12-04 (1).db",
            "fovea-pre-import-2026-12-04.db",
            ".fovea-bak-0123456789abcdef.tmp",
            "",
        ] {
            assert_eq!(parse_daily_backup_date(name), None, "name: {name:?}");
        }
    }
}
