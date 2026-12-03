//! OmniFocus 4-inspired visual palette and compact schedule formatting helpers.

use chrono::{Datelike, NaiveDateTime};
use cpui::{Color, Theme};
use fovea_core::{FloatingLocalDateTime, Task, TaskLifecycleStatus};

/// Semantic view accents matching the OmniFocus 4 reference palette.
pub const COLOR_INBOX: Color = Color::hex(0x5E6AD2);
pub const COLOR_PROJECTS: Color = Color::hex(0x2E90FA);
pub const COLOR_TAGS: Color = Color::hex(0x875BF7);
pub const COLOR_FLAGGED: Color = Color::hex(0xF79009);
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
    pub overdue: Color,

    pub inspector_bg: Color,
    pub inspector_card_bg: Color,
    pub inspector_field_bg: Color,
    pub inspector_border: Color,
    pub inspector_divider: Color,

    pub text_primary: Color,
    pub text_secondary: Color,
    pub text_muted: Color,
}

impl Palette {
    /// Derives Fovea's OmniFocus 4-inspired color palette for light or dark themes.
    pub fn from_theme(theme: &Theme) -> Self {
        if theme.is_dark() {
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
                flag_inherited: Color::hex(0xFB9E28).alpha(0.65),
                overdue: Color::hex(0xF97066),

                inspector_bg: Color::hex(0x1A1C22),
                inspector_card_bg: Color::hex(0x22252D),
                inspector_field_bg: Color::hex(0x292D36),
                inspector_border: Color::hex(0x323743),
                inspector_divider: Color::hex(0x2C303A),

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
                flag_inherited: COLOR_FLAGGED.alpha(0.62),
                overdue: COLOR_OVERDUE,

                inspector_bg: Color::hex(0xF3F4F6),
                inspector_card_bg: Color::hex(0xFFFFFF),
                inspector_field_bg: Color::hex(0xE7E9EE),
                inspector_border: Color::hex(0xE0E3E8),
                inspector_divider: Color::hex(0xE1E4EA),

                text_primary: Color::hex(0x111827),
                text_secondary: Color::hex(0x4B5563),
                text_muted: Color::hex(0x8A919E),
            }
        }
    }
}

/// Returns whether a task's effective due date is overdue relative to `now_local`.
///
/// Completed and dropped tasks are never marked overdue.
pub fn is_task_overdue(
    task: &Task,
    effective_due_at: Option<&FloatingLocalDateTime>,
    now_local: NaiveDateTime,
) -> bool {
    if task.lifecycle_status() != TaskLifecycleStatus::Active {
        return false;
    }
    effective_due_at.is_some_and(|due| due.to_naive() < now_local)
}

/// Formats a floating local schedule timestamp concisely for compact task metadata rows.
///
/// Omits the default wall-clock suffix (`00:00` for defer, `23:59` for due) while retaining
/// explicit non-default times (`HH:MM`).
pub fn format_compact_schedule(
    dt: &FloatingLocalDateTime,
    default_time: &str,
    reference_year: i32,
) -> String {
    let naive = dt.to_naive();
    let date_label = if naive.year() == reference_year {
        format!("{}/{}", naive.month(), naive.day())
    } else {
        let short_year = naive.year().rem_euclid(100);
        format!("{}/{}/{:02}", naive.month(), naive.day(), short_year)
    };
    let time_part = dt.time_part();
    if time_part == default_time {
        date_label
    } else {
        format!("{date_label} {time_part}")
    }
}

/// Extracts the first non-empty line of a note for single-line preview rendering.
pub fn first_note_line(note: Option<&str>) -> Option<&str> {
    note.and_then(|raw| raw.lines().map(str::trim).find(|line| !line.is_empty()))
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;
    use fovea_core::{normalize_defer_at, normalize_due_at};

    use super::{first_note_line, format_compact_schedule};

    #[test]
    fn formats_compact_dates_and_preserves_custom_times() {
        let same_year_due = normalize_due_at("2026-12-05").unwrap();
        assert_eq!(
            format_compact_schedule(&same_year_due, "23:59", 2026),
            "12/5"
        );

        let custom_time_due = normalize_due_at("2026-12-05T14:30").unwrap();
        assert_eq!(
            format_compact_schedule(&custom_time_due, "23:59", 2026),
            "12/5 14:30"
        );

        let next_year_due = normalize_due_at("2027-01-04").unwrap();
        assert_eq!(
            format_compact_schedule(&next_year_due, "23:59", 2026),
            "1/4/27"
        );

        let defer_default = normalize_defer_at("2026-12-06").unwrap();
        assert_eq!(
            format_compact_schedule(&defer_default, "00:00", 2026),
            "12/6"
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
