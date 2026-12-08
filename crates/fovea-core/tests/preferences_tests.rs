use std::fs;
use std::path::PathBuf;
use std::str::FromStr;

use fovea_core::{
    CoreError, CreateFolderInput, CreateProjectInput, DEFAULT_GLOBAL_QUICK_ENTRY_HOTKEY,
    DEFAULT_REVIEW_INTERVAL_DAYS, MAX_GLOBAL_HOTKEY_CHARS, MAX_REVIEW_INTERVAL_DAYS,
    MIN_REVIEW_INTERVAL_DAYS, ProjectType, SETTING_DEFAULT_REVIEW_INTERVAL_DAYS,
    SETTING_GLOBAL_QUICK_ENTRY_HOTKEY, SETTING_THEME_PREFERENCE, Storage, ThemePreference,
    UtcTimestamp,
};
use uuid::Uuid;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("fovea-{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).expect("temp dir should be created");
        Self { path }
    }

    fn path(&self) -> &PathBuf {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn read_setting_modified_at(storage: &Storage, key: &str) -> UtcTimestamp {
    let raw: String = storage
        .connection()
        .query_row(
            "SELECT modified_at FROM settings WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .expect("setting row should exist");
    UtcTimestamp::parse(&raw).expect("valid UTC timestamp")
}

#[test]
fn default_review_interval_defaults_to_seven_and_persists_across_reopen() {
    let dir = TempDirGuard::new("prefs-review-reopen");
    let db_path = dir.path().join("fovea.db");

    {
        let mut storage = Storage::open(&db_path).expect("open db");
        assert_eq!(
            storage.get_default_review_interval_days().unwrap(),
            Some(DEFAULT_REVIEW_INTERVAL_DAYS)
        );
        assert_eq!(
            storage.resolve_default_review_interval_days().unwrap(),
            Some(7)
        );

        storage
            .set_default_review_interval_days(Some(MIN_REVIEW_INTERVAL_DAYS))
            .unwrap();
        assert_eq!(storage.get_default_review_interval_days().unwrap(), Some(1));

        storage
            .set_default_review_interval_days(Some(MAX_REVIEW_INTERVAL_DAYS))
            .unwrap();
        assert_eq!(
            storage.get_default_review_interval_days().unwrap(),
            Some(365)
        );

        storage.set_default_review_interval_days(Some(14)).unwrap();
    }

    let reopened = Storage::open(&db_path).expect("reopen db");
    assert_eq!(
        reopened.get_default_review_interval_days().unwrap(),
        Some(14)
    );
}

#[test]
fn default_review_interval_validation_rejects_out_of_range_values() {
    let mut storage = Storage::open_in_memory().expect("in-memory storage");
    storage.set_default_review_interval_days(Some(10)).unwrap();

    for invalid in [0, MAX_REVIEW_INTERVAL_DAYS + 1, u32::MAX] {
        let err = storage
            .set_default_review_interval_days(Some(invalid))
            .expect_err("out-of-range review interval must fail");
        assert!(
            matches!(err, CoreError::Validation(_)),
            "expected Validation error for {invalid}, got {err:?}"
        );
    }

    // Rejected updates must not disturb the persisted valid value.
    assert_eq!(
        storage.get_default_review_interval_days().unwrap(),
        Some(10)
    );
}

#[test]
fn default_review_interval_handles_disable_legacy_formats_and_dirty_fallback() {
    let mut storage = Storage::open_in_memory().expect("in-memory storage");

    storage.set_default_review_interval_days(None).unwrap();
    assert_eq!(storage.get_default_review_interval_days().unwrap(), None);

    // Re-enable from disabled state.
    storage.set_default_review_interval_days(Some(30)).unwrap();
    assert_eq!(
        storage.get_default_review_interval_days().unwrap(),
        Some(30)
    );

    let now = UtcTimestamp::now();
    // Explicit disabled raw/JSON encodings.
    for raw_disabled in [
        "\"none\"", "none", "NONE", "\"off\"", "off", "\"0\"", "0", "null",
    ] {
        storage
            .connection()
            .execute(
                "INSERT INTO settings (key, value_json, modified_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
                (
                    SETTING_DEFAULT_REVIEW_INTERVAL_DAYS,
                    raw_disabled,
                    now.as_str(),
                ),
            )
            .unwrap();
        assert_eq!(
            storage.get_default_review_interval_days().unwrap(),
            None,
            "raw '{raw_disabled}' should decode as None"
        );
    }

    // Quoted or unquoted valid numbers.
    for (raw_valid, expected) in [("\"21\"", 21), (" 45 ", 45)] {
        storage
            .connection()
            .execute(
                "UPDATE settings SET value_json = ?1 WHERE key = ?2",
                (raw_valid, SETTING_DEFAULT_REVIEW_INTERVAL_DAYS),
            )
            .unwrap();
        assert_eq!(
            storage.get_default_review_interval_days().unwrap(),
            Some(expected)
        );
    }

    // Dirty or out-of-range legacy values must safely fall back to Some(7).
    for dirty in ["-5", "366", "\"garbage\"", "\"\"", "true", "{}", "[]"] {
        storage
            .connection()
            .execute(
                "UPDATE settings SET value_json = ?1 WHERE key = ?2",
                (dirty, SETTING_DEFAULT_REVIEW_INTERVAL_DAYS),
            )
            .unwrap();
        assert_eq!(
            storage.get_default_review_interval_days().unwrap(),
            Some(DEFAULT_REVIEW_INTERVAL_DAYS),
            "dirty value '{dirty}' should fall back to Some(7)"
        );
    }
}

#[test]
fn create_project_using_default_review_inherits_global_setting_including_disabled() {
    let mut storage = Storage::open_in_memory().expect("in-memory storage");
    let folder = storage
        .create_folder(CreateFolderInput {
            title: "工作".to_string(),
            ..Default::default()
        })
        .unwrap();

    // Unset global setting -> inherits 7 days.
    let p_default = storage
        .create_project_using_default_review("默认周期项目", Some(folder.id), ProjectType::Parallel)
        .unwrap();
    assert_eq!(p_default.review_interval_days, Some(7));
    assert_eq!(p_default.folder_id, Some(folder.id));
    assert_eq!(p_default.project_type, ProjectType::Parallel);

    // Custom global default -> inherits 21 days.
    storage.set_default_review_interval_days(Some(21)).unwrap();
    let p_custom = storage
        .create_project_using_default_review(
            String::from("三周回顾项目"),
            None,
            ProjectType::Sequential,
        )
        .unwrap();
    assert_eq!(p_custom.review_interval_days, Some(21));
    assert_eq!(p_custom.folder_id, None);
    assert_eq!(p_custom.project_type, ProjectType::Sequential);

    // Globally disabled -> newly created projects inherit None (review disabled).
    storage.set_default_review_interval_days(None).unwrap();
    let p_disabled = storage
        .create_project_using_default_review(
            "免回顾项目",
            Some(folder.id),
            ProjectType::SingleActions,
        )
        .unwrap();
    assert_eq!(p_disabled.review_interval_days, None);
    assert_eq!(p_disabled.project_type, ProjectType::SingleActions);
}

#[test]
fn create_project_input_helpers_preserve_explicit_none_backward_compatibility() {
    let mut storage = Storage::open_in_memory().expect("in-memory storage");
    storage.set_default_review_interval_days(Some(14)).unwrap();

    // Helper populates global default automatically.
    let input = CreateProjectInput::for_storage_defaults(&storage, "自动继承").unwrap();
    assert_eq!(input.review_interval_days, Some(14));
    let inherited = storage.create_project(input).unwrap();
    assert_eq!(inherited.review_interval_days, Some(14));

    // Explicit helper with resolved Option<u32>.
    let disabled_input = CreateProjectInput::with_global_default_review("显式关闭", None);
    assert_eq!(disabled_input.review_interval_days, None);
    let disabled = storage.create_project(disabled_input).unwrap();
    assert_eq!(disabled.review_interval_days, None);

    // Legacy struct literal passing review_interval_days: None still explicitly disables review.
    let legacy_none = storage
        .create_project(CreateProjectInput {
            title: "历史调用显式无回顾".to_string(),
            review_interval_days: None,
            ..CreateProjectInput::default()
        })
        .unwrap();
    assert_eq!(legacy_none.review_interval_days, None);
}

#[test]
fn theme_preference_enum_conversions_serde_and_lossy_parsing() {
    assert_eq!(ThemePreference::default(), ThemePreference::System);
    assert_eq!(ThemePreference::System.as_str(), "system");
    assert_eq!(ThemePreference::Light.as_str(), "light");
    assert_eq!(ThemePreference::Dark.as_str(), "dark");
    assert_eq!(ThemePreference::Dark.to_string(), "dark");

    assert_eq!(
        ThemePreference::from_str("system").unwrap(),
        ThemePreference::System
    );
    assert_eq!(
        ThemePreference::from_str("light").unwrap(),
        ThemePreference::Light
    );
    assert_eq!(
        ThemePreference::from_str("dark").unwrap(),
        ThemePreference::Dark
    );
    assert!(matches!(
        ThemePreference::from_str("sepia"),
        Err(CoreError::Validation(_))
    ));

    // Serde snake_case round-trip.
    let serialized = serde_json::to_string(&ThemePreference::Dark).unwrap();
    assert_eq!(serialized, "\"dark\"");
    let deserialized: ThemePreference = serde_json::from_str(&serialized).unwrap();
    assert_eq!(deserialized, ThemePreference::Dark);

    // Lossy parsing handles whitespace, case, JSON quotes, and unknown fallbacks.
    assert_eq!(
        ThemePreference::from_persisted_lossy("  DARK "),
        ThemePreference::Dark
    );
    assert_eq!(
        ThemePreference::from_persisted_lossy("\"Light\""),
        ThemePreference::Light
    );
    assert_eq!(
        ThemePreference::from_persisted_lossy("system"),
        ThemePreference::System
    );
    assert_eq!(
        ThemePreference::from_persisted_lossy("unknown"),
        ThemePreference::System
    );
    assert_eq!(
        ThemePreference::from_persisted_lossy(""),
        ThemePreference::System
    );
}

#[test]
fn theme_preference_persists_across_reopen_and_falls_back_on_dirty_values() {
    let dir = TempDirGuard::new("prefs-theme-reopen");
    let db_path = dir.path().join("fovea.db");

    {
        let mut storage = Storage::open(&db_path).expect("open db");
        assert_eq!(
            storage.get_theme_preference().unwrap(),
            ThemePreference::System
        );

        storage
            .set_theme_preference(ThemePreference::Light)
            .unwrap();
        assert_eq!(
            storage.get_theme_preference().unwrap(),
            ThemePreference::Light
        );

        storage.set_theme_preference(ThemePreference::Dark).unwrap();
    }

    let reopened = Storage::open(&db_path).expect("reopen db");
    assert_eq!(
        reopened.get_theme_preference().unwrap(),
        ThemePreference::Dark
    );

    // Corrupt / unknown values safely fall back to System.
    for dirty in ["\"solarized\"", "high_contrast", "123", "null", "{}"] {
        reopened
            .connection()
            .execute(
                "UPDATE settings SET value_json = ?1 WHERE key = ?2",
                (dirty, SETTING_THEME_PREFERENCE),
            )
            .unwrap();
        assert_eq!(
            reopened.get_theme_preference().unwrap(),
            ThemePreference::System,
            "dirty value '{dirty}' should fall back to System"
        );
    }
}

#[test]
fn default_times_default_to_factory_and_persist_across_reopen() {
    use fovea_core::storage::SETTING_DEFAULT_SCHEDULE_TIMES;
    use fovea_core::{DefaultTimes, ScheduleKind, TimeOfDay};

    let dir = TempDirGuard::new("prefs-default-times-reopen");
    let db_path = dir.path().join("fovea.db");
    let custom = DefaultTimes {
        defer: TimeOfDay::new(8, 0).unwrap(),
        planned: TimeOfDay::new(9, 30).unwrap(),
        due: TimeOfDay::new(18, 45).unwrap(),
    };

    {
        let mut storage = Storage::open(&db_path).expect("open file db");
        let factory = storage.get_default_times().unwrap();
        assert_eq!(factory, DefaultTimes::FACTORY);
        assert_eq!(factory.defer.to_string(), "00:00");
        assert_eq!(factory.planned.to_string(), "00:00");
        assert_eq!(factory.due.to_string(), "17:00");

        storage.set_default_times(custom).unwrap();
        assert_eq!(storage.get_default_times().unwrap(), custom);
        let first_modified = read_setting_modified_at(&storage, SETTING_DEFAULT_SCHEDULE_TIMES);

        // Changing a single kind keeps the other two and advances `modified_at`.
        let due_only = custom.with_kind(ScheduleKind::Due, TimeOfDay::new(21, 15).unwrap());
        storage.set_default_times(due_only).unwrap();
        assert_eq!(storage.get_default_times().unwrap(), due_only);
        assert!(
            read_setting_modified_at(&storage, SETTING_DEFAULT_SCHEDULE_TIMES) > first_modified,
            "default times modified_at must advance monotonically"
        );
        let stored: String = storage
            .connection()
            .query_row(
                "SELECT value_json FROM settings WHERE key = ?1",
                [SETTING_DEFAULT_SCHEDULE_TIMES],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            stored,
            r#"{"defer":"08:00","planned":"09:30","due":"21:15"}"#
        );
    }

    let reopened = Storage::open(&db_path).expect("reopen file db");
    let persisted = reopened.get_default_times().unwrap();
    assert_eq!(persisted.defer.to_string(), "08:00");
    assert_eq!(persisted.planned.to_string(), "09:30");
    assert_eq!(persisted.due.to_string(), "21:15");
}

#[test]
fn default_times_fall_back_per_entry_on_bad_stored_values() {
    use fovea_core::DefaultTimes;
    use fovea_core::storage::SETTING_DEFAULT_SCHEDULE_TIMES;

    let storage = Storage::open_in_memory().expect("in-memory storage");
    let now = UtcTimestamp::now();
    let write_raw = |raw: &str| {
        storage
            .connection()
            .execute(
                "INSERT INTO settings (key, value_json, modified_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
                (SETTING_DEFAULT_SCHEDULE_TIMES, raw, now.as_str()),
            )
            .unwrap();
    };
    let read = || {
        let times = storage.get_default_times().unwrap();
        (
            times.defer.to_string(),
            times.planned.to_string(),
            times.due.to_string(),
        )
    };
    let triple = |defer: &str, planned: &str, due: &str| {
        (defer.to_string(), planned.to_string(), due.to_string())
    };

    // Anything that is not a JSON object decodes as the factory defaults.
    for dirty in [
        "",
        "garbage",
        "null",
        "true",
        "17",
        "\"18:00\"",
        "[\"08:00\",\"09:00\",\"18:00\"]",
        "{\"due\":\"18:00\"",
    ] {
        write_raw(dirty);
        assert_eq!(
            storage.get_default_times().unwrap(),
            DefaultTimes::FACTORY,
            "dirty value '{dirty}' should fall back to the factory defaults"
        );
    }

    // A valid entry survives next to missing, mistyped, or out-of-range siblings.
    for (raw, expected) in [
        ("{}", triple("00:00", "00:00", "17:00")),
        (r#"{"due":"18:30"}"#, triple("00:00", "00:00", "18:30")),
        (
            r#"{"defer":"06:45","planned":"25:00","due":"18:30"}"#,
            triple("06:45", "00:00", "18:30"),
        ),
        (
            r#"{"defer":"8:05","planned":"09:60","due":1800}"#,
            triple("08:05", "00:00", "17:00"),
        ),
        (
            r#"{"defer":null,"planned":"7pm","due":"23:59","extra":"ignored"}"#,
            triple("00:00", "00:00", "23:59"),
        ),
        (
            r#" {"defer":"","planned":"12:00:00","due":"-1:00"} "#,
            triple("00:00", "00:00", "17:00"),
        ),
    ] {
        write_raw(raw);
        assert_eq!(read(), expected, "stored value {raw}");
    }
}

#[test]
fn changing_default_times_never_rewrites_stored_schedule_times() {
    use fovea_core::{CreateTaskInput, DefaultTimes, TimeOfDay, normalize_due_at};

    let mut storage = Storage::open_in_memory().expect("in-memory storage");
    let end_of_day = storage
        .create_task(CreateTaskInput {
            title: "旧的截止时刻".to_string(),
            defer_at: Some(fovea_core::normalize_defer_at("2026-12-10T00:00").unwrap()),
            planned_at: Some(fovea_core::normalize_defer_at("2026-12-11T00:00").unwrap()),
            due_at: Some(normalize_due_at("2026-12-20T23:59").unwrap()),
            ..CreateTaskInput::default()
        })
        .unwrap();
    let factory_due = storage
        .create_task(CreateTaskInput {
            title: "出厂默认截止时刻".to_string(),
            due_at: Some(normalize_due_at("2026-12-21").unwrap()),
            ..CreateTaskInput::default()
        })
        .unwrap();
    assert_eq!(
        factory_due.due_at.as_ref().unwrap().as_str(),
        "2026-12-21T17:00"
    );

    storage
        .set_default_times(DefaultTimes {
            defer: TimeOfDay::new(8, 0).unwrap(),
            planned: TimeOfDay::new(9, 0).unwrap(),
            due: TimeOfDay::new(12, 0).unwrap(),
        })
        .unwrap();

    let reread = storage.get_task(end_of_day.id).unwrap().unwrap();
    assert_eq!(reread.defer_at.unwrap().as_str(), "2026-12-10T00:00");
    assert_eq!(reread.planned_at.unwrap().as_str(), "2026-12-11T00:00");
    assert_eq!(reread.due_at.unwrap().as_str(), "2026-12-20T23:59");
    let reread_factory = storage.get_task(factory_due.id).unwrap().unwrap();
    assert_eq!(reread_factory.due_at.unwrap().as_str(), "2026-12-21T17:00");
}

#[test]
fn json_export_and_import_transfers_default_times_to_fresh_storage() {
    use fovea_core::storage::SETTING_DEFAULT_SCHEDULE_TIMES;
    use fovea_core::{DefaultTimes, TimeOfDay};

    let custom = DefaultTimes {
        defer: TimeOfDay::new(7, 30).unwrap(),
        planned: TimeOfDay::new(10, 0).unwrap(),
        due: TimeOfDay::new(19, 0).unwrap(),
    };
    let mut source = Storage::open_in_memory().expect("source storage");
    source.set_default_times(custom).unwrap();

    let json = source.export_json().expect("export json");
    assert!(json.contains(SETTING_DEFAULT_SCHEDULE_TIMES));

    let mut target = Storage::open_in_memory().expect("target storage");
    assert_eq!(target.get_default_times().unwrap(), DefaultTimes::FACTORY);
    target.import_json(&json).expect("import json");
    assert_eq!(target.get_default_times().unwrap(), custom);
}

#[test]
fn global_quick_entry_hotkey_defaults_persists_and_disables_across_reopen() {
    let dir = TempDirGuard::new("prefs-hotkey-reopen");
    let db_path = dir.path().join("fovea.db");

    {
        let mut storage = Storage::open(&db_path).expect("open db");
        assert_eq!(
            storage.get_global_quick_entry_hotkey().unwrap(),
            Some(DEFAULT_GLOBAL_QUICK_ENTRY_HOTKEY.to_string())
        );

        storage
            .set_global_quick_entry_hotkey(Some("  Ctrl + Shift + N  "))
            .unwrap();
        assert_eq!(
            storage.get_global_quick_entry_hotkey().unwrap(),
            Some("Ctrl+Shift+N".to_string())
        );

        storage
            .set_global_quick_entry_hotkey(Some("Win+Alt+F12"))
            .unwrap();
        assert_eq!(
            storage.get_global_quick_entry_hotkey().unwrap(),
            Some("Win+Alt+F12".to_string())
        );

        storage
            .set_global_quick_entry_hotkey(Some("Cmd+Shift+Space"))
            .unwrap();
    }

    {
        let mut reopened = Storage::open(&db_path).expect("reopen db");
        assert_eq!(
            reopened.get_global_quick_entry_hotkey().unwrap(),
            Some("Cmd+Shift+Space".to_string())
        );

        // Disable hotkey explicitly via None.
        reopened.set_global_quick_entry_hotkey(None).unwrap();
        assert_eq!(reopened.get_global_quick_entry_hotkey().unwrap(), None);
    }

    let reopened_disabled = Storage::open(&db_path).expect("reopen db again");
    assert_eq!(
        reopened_disabled.get_global_quick_entry_hotkey().unwrap(),
        None
    );
}

#[test]
fn global_quick_entry_hotkey_validation_rejects_invalid_specs() {
    let mut storage = Storage::open_in_memory().expect("in-memory storage");
    storage
        .set_global_quick_entry_hotkey(Some("Ctrl+Alt+K"))
        .unwrap();

    let too_long = format!("Ctrl+Alt+{}", "A".repeat(MAX_GLOBAL_HOTKEY_CHARS));
    let invalid_cases = [
        "",
        "   ",
        "disabled",
        "Space",
        "F12",
        "Ctrl",
        "Ctrl+Alt",
        "Ctrl+",
        "+Space",
        "Ctrl++Space",
        "Foo+Space",
        "Space+Ctrl",
        "Ctrl+A+B",
        "Ctrl+Ctrl+Space",
        "Win+Cmd+K",
        "Ctrl+Alt+My Space",
        "Ctrl+\nK",
        too_long.as_str(),
    ];

    for bad in invalid_cases {
        let err = storage
            .set_global_quick_entry_hotkey(Some(bad))
            .expect_err("invalid hotkey must be rejected");
        assert!(
            matches!(err, CoreError::Validation(_)),
            "expected Validation error for '{bad}', got {err:?}"
        );
    }

    // Previously valid setting remains untouched.
    assert_eq!(
        storage.get_global_quick_entry_hotkey().unwrap(),
        Some("Ctrl+Alt+K".to_string())
    );
}

#[test]
fn global_quick_entry_hotkey_handles_legacy_disabled_and_dirty_db_rows() {
    let storage = Storage::open_in_memory().expect("in-memory storage");
    let now = UtcTimestamp::now();

    for disabled_raw in ["\"disabled\"", "disabled", "DISABLED", "\"\"", "", "null"] {
        storage
            .connection()
            .execute(
                "INSERT INTO settings (key, value_json, modified_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
                (
                    SETTING_GLOBAL_QUICK_ENTRY_HOTKEY,
                    disabled_raw,
                    now.as_str(),
                ),
            )
            .unwrap();
        assert_eq!(
            storage.get_global_quick_entry_hotkey().unwrap(),
            None,
            "raw '{disabled_raw}' should decode as disabled (None)"
        );
    }

    // Trims surrounding whitespace on persisted hotkey specs.
    storage
        .connection()
        .execute(
            "UPDATE settings SET value_json = ?1 WHERE key = ?2",
            ("\"  Alt+Shift+Q  \"", SETTING_GLOBAL_QUICK_ENTRY_HOTKEY),
        )
        .unwrap();
    assert_eq!(
        storage.get_global_quick_entry_hotkey().unwrap(),
        Some("Alt+Shift+Q".to_string())
    );

    // Dirty non-string JSON falls back to default hotkey.
    storage
        .connection()
        .execute(
            "UPDATE settings SET value_json = ?1 WHERE key = ?2",
            ("42", SETTING_GLOBAL_QUICK_ENTRY_HOTKEY),
        )
        .unwrap();
    assert_eq!(
        storage.get_global_quick_entry_hotkey().unwrap(),
        Some(DEFAULT_GLOBAL_QUICK_ENTRY_HOTKEY.to_string())
    );
}

#[test]
fn setting_updates_monotonically_advance_modified_at() {
    let mut storage = Storage::open_in_memory().expect("in-memory storage");

    storage.set_default_review_interval_days(Some(7)).unwrap();
    let r1 = read_setting_modified_at(&storage, SETTING_DEFAULT_REVIEW_INTERVAL_DAYS);
    storage.set_default_review_interval_days(Some(14)).unwrap();
    let r2 = read_setting_modified_at(&storage, SETTING_DEFAULT_REVIEW_INTERVAL_DAYS);
    assert!(
        r2 > r1,
        "review interval modified_at must advance monotonically"
    );

    storage
        .set_theme_preference(ThemePreference::Light)
        .unwrap();
    let t1 = read_setting_modified_at(&storage, SETTING_THEME_PREFERENCE);
    storage.set_theme_preference(ThemePreference::Dark).unwrap();
    let t2 = read_setting_modified_at(&storage, SETTING_THEME_PREFERENCE);
    assert!(t2 > t1, "theme modified_at must advance monotonically");

    storage
        .set_global_quick_entry_hotkey(Some("Ctrl+Alt+Space"))
        .unwrap();
    let h1 = read_setting_modified_at(&storage, SETTING_GLOBAL_QUICK_ENTRY_HOTKEY);
    storage.set_global_quick_entry_hotkey(None).unwrap();
    let h2 = read_setting_modified_at(&storage, SETTING_GLOBAL_QUICK_ENTRY_HOTKEY);
    assert!(h2 > h1, "hotkey modified_at must advance monotonically");
}

#[test]
fn json_export_and_import_transfers_all_three_preferences_to_fresh_storage() {
    let mut source = Storage::open_in_memory().expect("source storage");
    source.set_default_review_interval_days(Some(28)).unwrap();
    source.set_theme_preference(ThemePreference::Dark).unwrap();
    source
        .set_global_quick_entry_hotkey(Some("Ctrl+Shift+Space"))
        .unwrap();

    let json = source.export_json().expect("export json");

    let mut target = Storage::open_in_memory().expect("target storage");
    let report = target.import_json(&json).expect("import json");
    assert_eq!(report.settings.inserted, 3);
    assert_eq!(report.settings.updated, 0);
    assert_eq!(report.settings.unchanged, 0);

    assert_eq!(target.get_default_review_interval_days().unwrap(), Some(28));
    assert_eq!(
        target.get_theme_preference().unwrap(),
        ThemePreference::Dark
    );
    assert_eq!(
        target.get_global_quick_entry_hotkey().unwrap(),
        Some("Ctrl+Shift+Space".to_string())
    );

    // Also verify disabled (None) states export and import cleanly.
    source.set_default_review_interval_days(None).unwrap();
    source.set_global_quick_entry_hotkey(None).unwrap();
    let json_disabled = source.export_json().expect("export disabled json");

    let report2 = target
        .import_json(&json_disabled)
        .expect("import disabled json");
    assert_eq!(report2.settings.updated, 2);
    assert_eq!(report2.settings.unchanged, 1); // theme unchanged
    assert_eq!(target.get_default_review_interval_days().unwrap(), None);
    assert_eq!(target.get_global_quick_entry_hotkey().unwrap(), None);
    assert_eq!(
        target.get_theme_preference().unwrap(),
        ThemePreference::Dark
    );
}

#[test]
fn json_import_merge_lww_resolves_preference_conflicts_by_modified_at() {
    let mut local = Storage::open_in_memory().expect("local storage");
    let mut remote = Storage::open_in_memory().expect("remote storage");

    local.set_default_review_interval_days(Some(10)).unwrap();
    local.set_theme_preference(ThemePreference::Light).unwrap();
    local
        .set_global_quick_entry_hotkey(Some("Ctrl+Alt+L"))
        .unwrap();

    remote.set_default_review_interval_days(Some(30)).unwrap();
    remote.set_theme_preference(ThemePreference::Dark).unwrap();
    remote
        .set_global_quick_entry_hotkey(Some("Ctrl+Shift+R"))
        .unwrap();

    // Craft deterministic LWW timestamps:
    // - default_review_interval_days: remote (T+2) > local (T+1) -> remote wins (Some(30))
    // - theme_preference:             remote (T+1) < local (T+2) -> local wins (Light)
    // - global_quick_entry_hotkey:    remote (T+2) == local (T+2) -> tie keeps local ("Ctrl+Alt+L")
    let t1 = "2026-12-06T01:00:00.000Z";
    let t2 = "2026-12-06T02:00:00.000Z";

    for (key, ts) in [
        (SETTING_DEFAULT_REVIEW_INTERVAL_DAYS, t1),
        (SETTING_THEME_PREFERENCE, t2),
        (SETTING_GLOBAL_QUICK_ENTRY_HOTKEY, t2),
    ] {
        local
            .connection()
            .execute(
                "UPDATE settings SET modified_at = ?1 WHERE key = ?2",
                (ts, key),
            )
            .unwrap();
    }
    for (key, ts) in [
        (SETTING_DEFAULT_REVIEW_INTERVAL_DAYS, t2),
        (SETTING_THEME_PREFERENCE, t1),
        (SETTING_GLOBAL_QUICK_ENTRY_HOTKEY, t2),
    ] {
        remote
            .connection()
            .execute(
                "UPDATE settings SET modified_at = ?1 WHERE key = ?2",
                (ts, key),
            )
            .unwrap();
    }

    let remote_doc = remote.export_document().expect("export remote doc");
    let report = local
        .import_document(&remote_doc)
        .expect("import remote into local");

    assert_eq!(report.settings.inserted, 0);
    assert_eq!(report.settings.updated, 1);
    assert_eq!(report.settings.unchanged, 2);

    assert_eq!(
        local.get_default_review_interval_days().unwrap(),
        Some(30),
        "newer remote default_review_interval_days must win"
    );
    assert_eq!(
        local.get_theme_preference().unwrap(),
        ThemePreference::Light,
        "newer local theme_preference must win"
    );
    assert_eq!(
        local.get_global_quick_entry_hotkey().unwrap(),
        Some("Ctrl+Alt+L".to_string()),
        "equal modified_at tie must keep local global_quick_entry_hotkey"
    );
}
