//! OmniFocus 4-inspired visual palette and compact schedule formatting helpers.

use chrono::{Datelike, NaiveDateTime, Timelike};
use cpui::{BaseColor, Color, IconName, Theme};
use fovea_core::{
    DefaultTimes, FloatingLocalDateTime, ProjectStatus, ProjectType, ScheduleKind, TagStatus,
    TaskItemView, TaskLifecycleStatus, TaskUrgency, TimeOfDay, compute_project_urgency,
};

/// Returns Fovea's standard CPUI light theme.
pub fn fovea_light_theme() -> Theme {
    Theme::light()
        .with_base_color(BaseColor::Gray)
        .with_accent(Color::hex(0x2E90FA))
}

/// Returns Fovea's standard CPUI dark theme.
pub fn fovea_dark_theme() -> Theme {
    Theme::dark()
        .with_base_color(BaseColor::Gray)
        .with_accent(Color::hex(0x53A8FF))
}

/// Semantic view accents matching the OmniFocus 4 reference palette.
pub const COLOR_INBOX: Color = Color::hex(0x5E6AD2);
pub const COLOR_PROJECTS: Color = Color::hex(0x2E90FA);
pub const COLOR_TAGS: Color = Color::hex(0x875BF7);
pub const COLOR_FORECAST: Color = Color::hex(0xF04438);
pub const COLOR_FLAGGED: Color = Color::hex(0xF79009);
pub const COLOR_REVIEW: Color = Color::hex(0x6172F3);
pub const COLOR_DUE_SOON: Color = Color::hex(0xB54708);
pub const COLOR_OVERDUE: Color = Color::hex(0xD92D20);

/// Resolved surface and ink tokens for the current CPUI [`Theme`] (Light or Dark).
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub is_dark: bool,
    pub toolbar_bg: Color,
    pub toolbar_divider: Color,
    pub toolbar_icon: Color,
    pub toolbar_icon_muted: Color,
    pub toolbar_label: Color,
    pub toolbar_hover: Color,
    pub toolbar_pressed: Color,
    pub toolbar_active_bg: Color,
    pub toolbar_active_fg: Color,

    pub rail_bg: Color,
    pub rail_divider: Color,
    pub rail_hover: Color,
    pub rail_active_bg: Color,
    pub rail_label: Color,
    pub rail_label_active: Color,
    pub rail_badge_bg: Color,
    pub rail_badge_fg: Color,

    pub outline_bg: Color,
    pub outline_header_bg: Color,
    pub outline_divider: Color,
    pub outline_hover: Color,
    pub outline_selected_bg: Color,
    pub outline_selected_tags_bg: Color,
    pub outline_badge_bg: Color,

    pub stage_bg: Color,
    pub row_hover: Color,
    pub row_divider: Color,
    pub selected_card_bg: Color,
    pub selected_card_fg: Color,
    pub selected_meta_fg: Color,
    pub selected_placeholder_fg: Color,

    pub circle_stroke: Color,
    pub circle_hover_fill: Color,
    pub circle_done_fill: Color,
    pub circle_done_check: Color,
    pub flag_inactive: Color,
    pub flag_active: Color,
    pub flag_inherited: Color,
    pub flag_inherited_bg: Color,
    pub flag_inherited_border: Color,
    pub due_soon: Color,
    pub due_soon_bg: Color,
    pub due_soon_border: Color,
    pub due_soon_selected_bg: Color,
    pub overdue: Color,

    pub status_active: Color,
    pub status_on_hold: Color,
    pub status_completed: Color,
    pub status_dropped: Color,

    pub inspector_bg: Color,
    pub inspector_card_bg: Color,
    pub inspector_field_bg: Color,
    pub inspector_border: Color,
    pub inspector_divider: Color,
    pub inspector_seg_active_bg: Color,
    pub inspector_seg_active_fg: Color,
    pub inspector_seg_hover_bg: Color,
    pub inspector_seg_pressed_bg: Color,
    pub inspector_seg_divider: Color,
    pub inspector_pill_bg: Color,

    pub text_primary: Color,
    pub text_secondary: Color,
    pub text_muted: Color,
}

impl Palette {
    /// Derives Fovea's OmniFocus 4-inspired color palette for light or dark themes.
    pub fn from_theme(theme: &Theme) -> Self {
        Self::for_dark_mode(theme.is_dark())
    }

    /// Derives Fovea's OmniFocus 4-inspired color palette directly from an explicit dark-mode flag.
    pub fn for_dark_mode(is_dark: bool) -> Self {
        if is_dark {
            Self {
                is_dark: true,
                toolbar_bg: Color::hex(0x1E2026),
                toolbar_divider: Color::hex(0x2E313A),
                toolbar_icon: Color::hex(0xD4D8E1),
                toolbar_icon_muted: Color::hex(0x5E6472),
                toolbar_label: Color::hex(0x9BA2B0),
                toolbar_hover: Color::hex(0x2B2E37),
                toolbar_pressed: Color::hex(0x343844),
                toolbar_active_bg: Color::hex(0x263B5E),
                toolbar_active_fg: Color::hex(0x7CB8FF),

                rail_bg: Color::hex(0x17191E),
                rail_divider: Color::hex(0x2B2E37),
                rail_hover: Color::hex(0x23262F),
                rail_active_bg: Color::hex(0x262A36),
                rail_label: Color::hex(0x9DA4B2),
                rail_label_active: Color::hex(0xF3F4F6),
                rail_badge_bg: Color::hex(0x586074),
                rail_badge_fg: Color::hex(0xFFFFFF),

                outline_bg: Color::hex(0x1B1D24),
                outline_header_bg: Color::hex(0x1F2129),
                outline_divider: Color::hex(0x2B2E37),
                outline_hover: Color::hex(0x252833),
                outline_selected_bg: Color::hex(0x223A5E),
                outline_selected_tags_bg: Color::hex(0x322657),
                outline_badge_bg: Color::hex(0x2D313D),

                stage_bg: Color::hex(0x121318),
                row_hover: Color::hex(0x1B1D24),
                row_divider: Color::hex(0x23262E),
                selected_card_bg: Color::hex(0x1F3A5F),
                selected_card_fg: Color::hex(0xF8FAFC),
                selected_meta_fg: Color::hex(0xCBD5E1),
                selected_placeholder_fg: Color::hex(0x88A0BD),

                circle_stroke: Color::hex(0x8B94A7),
                circle_hover_fill: Color::hex(0x53A8FF).alpha(0.18),
                circle_done_fill: Color::hex(0x5E6AD2),
                circle_done_check: Color::hex(0xFFFFFF),
                flag_inactive: Color::hex(0x646C7C),
                flag_active: Color::hex(0xFB9E28),
                flag_inherited: Color::hex(0xFB9E28).alpha(0.75),
                flag_inherited_bg: Color::hex(0xFB9E28).alpha(0.14),
                flag_inherited_border: Color::hex(0xFB9E28).alpha(0.45),
                due_soon: Color::hex(0xFDB022),
                due_soon_bg: Color::hex(0xF79009).alpha(0.18),
                due_soon_border: Color::hex(0xFDB022).alpha(0.48),
                due_soon_selected_bg: Color::hex(0xF79009).alpha(0.24),
                overdue: Color::hex(0xF97066),

                status_active: Color::hex(0x53A8FF),
                status_on_hold: Color::hex(0xFBBF24),
                status_completed: Color::hex(0x4ADE80),
                status_dropped: Color::hex(0x7C8494),

                inspector_bg: Color::hex(0x1A1C22),
                inspector_card_bg: Color::hex(0x22252D),
                inspector_field_bg: Color::hex(0x292D36),
                inspector_border: Color::hex(0x323743),
                inspector_divider: Color::hex(0x2C303A),
                inspector_seg_active_bg: Color::hex(0x4E5566),
                inspector_seg_active_fg: Color::hex(0xF9FAFB),
                inspector_seg_hover_bg: Color::hex(0x333846),
                inspector_seg_pressed_bg: Color::hex(0x3C4252),
                inspector_seg_divider: Color::hex(0x383E4C),
                inspector_pill_bg: Color::hex(0x2E3340),

                text_primary: Color::hex(0xF3F4F6),
                text_secondary: Color::hex(0xCBD5E1),
                text_muted: Color::hex(0x8E96A4),
            }
        } else {
            Self {
                is_dark: false,
                toolbar_bg: Color::hex(0xF3F4F6),
                toolbar_divider: Color::hex(0xDCDFE4),
                toolbar_icon: Color::hex(0x4B5563),
                toolbar_icon_muted: Color::hex(0xB9BFC9),
                toolbar_label: Color::hex(0x6B7280),
                toolbar_hover: Color::hex(0xE5E7EB),
                toolbar_pressed: Color::hex(0xD8DCE2),
                toolbar_active_bg: Color::hex(0xDCEBFF),
                toolbar_active_fg: Color::hex(0x2563EB),

                rail_bg: Color::hex(0xECEEF2),
                rail_divider: Color::hex(0xDCDFE4),
                rail_hover: Color::hex(0xE2E5EC),
                rail_active_bg: Color::hex(0xE0E4EC),
                rail_label: Color::hex(0x525866),
                rail_label_active: Color::hex(0x1F2937),
                rail_badge_bg: Color::hex(0x8F95A8),
                rail_badge_fg: Color::hex(0xFFFFFF),

                outline_bg: Color::hex(0xF7F8FA),
                outline_header_bg: Color::hex(0xF3F4F6),
                outline_divider: Color::hex(0xE2E5EC),
                outline_hover: Color::hex(0xECEFF4),
                outline_selected_bg: Color::hex(0xDCEBFF),
                outline_selected_tags_bg: Color::hex(0xEFE8FF),
                outline_badge_bg: Color::hex(0xE5E7EB),

                stage_bg: Color::hex(0xFFFFFF),
                row_hover: Color::hex(0xF5F7FA),
                row_divider: Color::hex(0xEFF1F5),
                selected_card_bg: Color::hex(0xCFE4FF),
                selected_card_fg: Color::hex(0x0F172A),
                selected_meta_fg: Color::hex(0x3B4B61),
                selected_placeholder_fg: Color::hex(0x7B8EA8),

                circle_stroke: Color::hex(0x4B5563),
                circle_hover_fill: Color::hex(0x2E90FA).alpha(0.14),
                circle_done_fill: Color::hex(0x5E6AD2),
                circle_done_check: Color::hex(0xFFFFFF),
                flag_inactive: Color::hex(0x9CA3AF),
                flag_active: COLOR_FLAGGED,
                flag_inherited: Color::hex(0xF79009).alpha(0.72),
                flag_inherited_bg: COLOR_FLAGGED.alpha(0.11),
                flag_inherited_border: COLOR_FLAGGED.alpha(0.42),
                due_soon: COLOR_DUE_SOON,
                due_soon_bg: Color::hex(0xFEF0C7),
                due_soon_border: Color::hex(0xF59E0B).alpha(0.55),
                due_soon_selected_bg: Color::hex(0xFEF3C7),
                overdue: COLOR_OVERDUE,

                status_active: COLOR_PROJECTS,
                status_on_hold: Color::hex(0xD97706),
                status_completed: Color::hex(0x16A34A),
                status_dropped: Color::hex(0x9CA3AF),

                inspector_bg: Color::hex(0xF5F6F8),
                inspector_card_bg: Color::hex(0xFFFFFF),
                inspector_field_bg: Color::hex(0xE6E8ED),
                inspector_border: Color::hex(0xE0E3E8),
                inspector_divider: Color::hex(0xE1E4EA),
                inspector_seg_active_bg: Color::hex(0x9EA2AA),
                inspector_seg_active_fg: Color::hex(0xFFFFFF),
                inspector_seg_hover_bg: Color::hex(0xDBDDE4),
                inspector_seg_pressed_bg: Color::hex(0xCFD2DA),
                inspector_seg_divider: Color::hex(0xD1D5DE),
                inspector_pill_bg: Color::hex(0xECEEF2),

                text_primary: Color::hex(0x111827),
                text_secondary: Color::hex(0x4B5563),
                text_muted: Color::hex(0x8A919E),
            }
        }
    }

    /// Returns the semantic color for a project's lifecycle status.
    pub const fn project_status_color(&self, status: ProjectStatus) -> Color {
        match status {
            ProjectStatus::Active => self.status_active,
            ProjectStatus::OnHold => self.status_on_hold,
            ProjectStatus::Completed => self.status_completed,
            ProjectStatus::Dropped => self.status_dropped,
        }
    }
}

/// Simplified Chinese display label for [`TaskLifecycleStatus`].
pub const fn task_status_label(status: TaskLifecycleStatus) -> &'static str {
    match status {
        TaskLifecycleStatus::Active => "活跃",
        TaskLifecycleStatus::Completed => "已完成",
        TaskLifecycleStatus::Dropped => "已放弃",
    }
}

/// Simplified Chinese display label for [`ProjectStatus`].
pub const fn project_status_label(status: ProjectStatus) -> &'static str {
    match status {
        ProjectStatus::Active => "进行中",
        ProjectStatus::OnHold => "搁置",
        ProjectStatus::Completed => "已完成",
        ProjectStatus::Dropped => "已放弃",
    }
}

/// Concise Simplified Chinese label for [`ProjectType`] (`顺序` / `并行` / `单项`).
pub const fn project_type_short_label(project_type: ProjectType) -> &'static str {
    match project_type {
        ProjectType::Sequential => "顺序",
        ProjectType::Parallel => "并行",
        ProjectType::SingleActions => "单项",
    }
}

/// Semantic icon representing [`ProjectStatus`] in project outline rows and headers.
pub const fn project_status_icon(status: ProjectStatus) -> IconName {
    match status {
        ProjectStatus::Active => IconName::Play,
        ProjectStatus::OnHold => IconName::Pause,
        ProjectStatus::Completed => IconName::Check,
        ProjectStatus::Dropped => IconName::MinusCircle,
    }
}

/// Simplified Chinese display label for [`TagStatus`].
pub const fn tag_status_label(status: TagStatus) -> &'static str {
    match status {
        TagStatus::Active => "活跃",
        TagStatus::OnHold => "搁置",
    }
}

/// Returns the orthogonal time urgency (`None`, `DueSoon`, `Overdue`) for a hydrated task
/// relative to `now_local` using `due_soon_days` (from `settings.due_soon_days`), delegating
/// directly to `fovea-core`'s [`TaskItemView::urgency_with_threshold`] rules (excluding
/// completed/dropped tasks, completed/dropped projects, and tasks with completed/dropped
/// ancestor tasks).
pub fn task_urgency(
    item: &TaskItemView,
    now_local: NaiveDateTime,
    due_soon_days: u32,
) -> TaskUrgency {
    item.urgency_with_threshold(now_local, due_soon_days)
}

/// Returns whether a hydrated task is overdue relative to `now_local`, delegating directly
/// to `fovea-core`'s [`TaskItemView::urgency`] rules (excluding completed/dropped tasks,
/// completed/dropped projects, and tasks with completed/dropped ancestor tasks).
#[cfg(test)]
pub fn is_task_overdue(item: &TaskItemView, now_local: NaiveDateTime) -> bool {
    item.urgency(now_local) == TaskUrgency::Overdue
}

/// Returns whether `dt`'s wall-clock hour and minute match `default_time`.
pub fn schedule_matches_default_time(dt: &FloatingLocalDateTime, default_time: TimeOfDay) -> bool {
    let naive = dt.to_naive();
    naive.hour() == default_time.hour() && naive.minute() == default_time.minute()
}

/// Formats a floating local schedule timestamp concisely, folding the wall-clock suffix whenever
/// it equals `default_time` (`TimeOfDay`), and showing `HH:MM` whenever the task carries a
/// distinct explicit time.
pub fn format_compact_schedule_with_default(
    dt: &FloatingLocalDateTime,
    default_time: TimeOfDay,
    reference_year: i32,
) -> String {
    let naive = dt.to_naive();
    let date_label = if naive.year() == reference_year {
        format!("{}/{}", naive.month(), naive.day())
    } else {
        let short_year = naive.year().rem_euclid(100);
        format!("{}/{}/{:02}", naive.month(), naive.day(), short_year)
    };
    if schedule_matches_default_time(dt, default_time) {
        date_label
    } else {
        format!("{date_label} {}", dt.time_part())
    }
}

/// Field-aware wrapper over [`format_compact_schedule_with_default`] that folds the user's active
/// default wall-clock time for `kind` (`Defer`, `Planned`, or `Due`).
pub fn format_compact_schedule_for_kind(
    dt: &FloatingLocalDateTime,
    kind: ScheduleKind,
    default_times: DefaultTimes,
    reference_year: i32,
) -> String {
    format_compact_schedule_with_default(dt, default_times.for_kind(kind), reference_year)
}

/// Returns the time urgency (`None`, `DueSoon`, `Overdue`) for a project's own due date relative
/// to `now_local` using the configured `due_soon_days` threshold.
///
/// Completed and dropped projects always return [`TaskUrgency::None`].
pub fn project_urgency(
    status: ProjectStatus,
    due_at: Option<&FloatingLocalDateTime>,
    now_local: NaiveDateTime,
    due_soon_days: u32,
) -> TaskUrgency {
    compute_project_urgency(status, due_at, now_local, due_soon_days)
}

/// Formats a floating local schedule timestamp for inspector input fields (`YYYY-MM-DD HH:MM`).
pub fn format_inspector_schedule(dt: &FloatingLocalDateTime) -> String {
    format!("{} {}", dt.date_part(), dt.time_part())
}

/// Formats an estimated duration concisely for selected task cards (e.g., `30m`, `60m`).
pub fn format_duration_short(minutes: u32) -> String {
    format!("{minutes}m")
}

/// Formats an estimated duration cleanly for inspector headers (e.g., `30 分钟`, `1 小时 30 分钟`).
pub fn format_duration_long(minutes: u32) -> String {
    if minutes < 60 {
        format!("{minutes} 分钟")
    } else if minutes.is_multiple_of(60) {
        format!("{} 小时", minutes / 60)
    } else {
        format!("{} 小时 {} 分钟", minutes / 60, minutes % 60)
    }
}

/// Extracts the first non-empty line of a note for single-line preview rendering.
pub fn first_note_line(note: Option<&str>) -> Option<&str> {
    note.and_then(|raw| raw.lines().map(str::trim).find(|line| !line.is_empty()))
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;
    use fovea_core::{
        DefaultTimes, FloatingLocalDateTime, ScheduleKind, TimeOfDay, normalize_defer_at,
        normalize_due_at,
    };

    use super::{
        first_note_line, format_compact_schedule_for_kind, format_compact_schedule_with_default,
        schedule_matches_default_time,
    };

    #[test]
    fn formats_compact_dates_and_preserves_custom_times() {
        let same_year_due = normalize_due_at("2026-12-05T17:00").unwrap();
        assert_eq!(
            format_compact_schedule_for_kind(
                &same_year_due,
                ScheduleKind::Due,
                DefaultTimes::FACTORY,
                2026
            ),
            "12/5"
        );

        let custom_time_due = normalize_due_at("2026-12-05T14:30").unwrap();
        assert_eq!(
            format_compact_schedule_for_kind(
                &custom_time_due,
                ScheduleKind::Due,
                DefaultTimes::FACTORY,
                2026
            ),
            "12/5 14:30"
        );

        let explicit_late_due = normalize_due_at("2026-12-05T23:59").unwrap();
        assert_eq!(
            format_compact_schedule_for_kind(
                &explicit_late_due,
                ScheduleKind::Due,
                DefaultTimes::FACTORY,
                2026
            ),
            "12/5 23:59"
        );

        let next_year_due = normalize_due_at("2027-01-04T17:00").unwrap();
        assert_eq!(
            format_compact_schedule_for_kind(
                &next_year_due,
                ScheduleKind::Due,
                DefaultTimes::FACTORY,
                2026
            ),
            "1/4/27"
        );

        let defer_default = normalize_defer_at("2026-12-06").unwrap();
        assert_eq!(
            format_compact_schedule_for_kind(
                &defer_default,
                ScheduleKind::Defer,
                DefaultTimes::FACTORY,
                2026
            ),
            "12/6"
        );

        // Changing user default times dynamically shifts which wall-clock time folds.
        let custom_defaults = DefaultTimes {
            defer: TimeOfDay::new(8, 0).unwrap(),
            planned: TimeOfDay::new(9, 30).unwrap(),
            due: TimeOfDay::new(18, 0).unwrap(),
        };
        let due_1800 = FloatingLocalDateTime::parse_datetime("2026-12-20T18:00").unwrap();
        let due_1700 = FloatingLocalDateTime::parse_datetime("2026-12-20T17:00").unwrap();
        assert_eq!(
            format_compact_schedule_for_kind(&due_1800, ScheduleKind::Due, custom_defaults, 2026),
            "12/20"
        );
        assert_eq!(
            format_compact_schedule_for_kind(&due_1700, ScheduleKind::Due, custom_defaults, 2026),
            "12/20 17:00"
        );
        assert!(schedule_matches_default_time(
            &due_1800,
            custom_defaults.due
        ));
        assert!(!schedule_matches_default_time(
            &due_1700,
            custom_defaults.due
        ));
        assert_eq!(
            format_compact_schedule_with_default(
                &FloatingLocalDateTime::parse_datetime("2026-12-20T09:30").unwrap(),
                custom_defaults.planned,
                2026
            ),
            "12/20"
        );
        assert_eq!(
            format_compact_schedule_for_kind(
                &defer_default,
                ScheduleKind::Defer,
                custom_defaults,
                2026
            ),
            "12/6 00:00"
        );

        let _ = NaiveDate::from_ymd_opt(2026, 12, 3);
    }

    #[test]
    fn extracts_first_non_empty_note_line() {
        assert_eq!(first_note_line(None), None);
        assert_eq!(first_note_line(Some("   \n\t\n")), None);
        assert_eq!(
            first_note_line(Some("\n  第一行备注  \n第二行")),
            Some("第一行备注")
        );
    }
}
