//! OmniFocus 4-inspired repeat rule editor card (`F-42` fixed schedule & `F-43` after completion),
//! pure UI view models, JSON serialization compatibility helpers, Chinese summary formatting, and
//! compact task-row repeat badge rendering.
//!
//! Designed as a self-contained immediate-mode module that renders strictly from in-memory draft
//! state with zero SQLite I/O and emits typed [`RepeatUiAction`] events for the caller to persist.

use chrono::{Datelike, NaiveDate, Weekday};
use cpui::accesskit::Role;
use cpui::{
    Align, Color, CursorIcon, Date, Font, FontWeight, IconName, Key, Rect, Sizing, Style, Ui,
};
use fovea_core::{
    DefaultClockPolicy, RepeatAnchor, RepeatEndCondition, RepeatRule, RepeatUnit, RepeatWeekday,
    parse_smart_datetime,
};
use uuid::Uuid;

use crate::theme::{COLOR_INBOX, Palette, format_duration_long};
use crate::widgets::{canvas_activated, focusable_button_canvas};

/// Minimum allowed repeat interval (`1`).
pub const REPEAT_INTERVAL_MIN: u32 = 1;

/// Maximum allowed repeat interval (`999`).
pub const REPEAT_INTERVAL_MAX: u32 = 999;

/// All seven weekdays in Monday-first Simplified Chinese calendar order.
pub const ALL_WEEKDAYS: [Weekday; 7] = [
    Weekday::Mon,
    Weekday::Tue,
    Weekday::Wed,
    Weekday::Thu,
    Weekday::Fri,
    Weekday::Sat,
    Weekday::Sun,
];

const COLOR_TRANSPARENT: Color = Color::hex(0x000000).alpha(0.0);
const COLOR_WHITE: Color = Color::hex(0xFFFFFF);

/// UI-level repeat mode selector matching OmniFocus 4 (`无 | 固定周期 | 完成后`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RepeatModeUi {
    /// Non-repeating task.
    #[default]
    None,
    /// `F-42`: Repeat on a fixed schedule regardless of actual completion timestamp.
    FixedSchedule,
    /// `F-43`: Schedule the next occurrence relative to the actual completion date.
    AfterCompletion,
}

impl RepeatModeUi {
    /// Short Simplified Chinese segmented-control label.
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::None => "无",
            Self::FixedSchedule => "固定周期",
            Self::AfterCompletion => "完成后",
        }
    }

    /// Canonical wire string for JSON serialization.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::FixedSchedule => "fixed_schedule",
            Self::AfterCompletion => "after_completion",
        }
    }

    /// Parses canonical or alias mode strings (case-insensitive).
    pub fn from_str_loose(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "none" | "off" | "never" => Some(Self::None),
            "fixed_schedule" | "fixedschedule" | "fixed" | "schedule" | "regularly" => {
                Some(Self::FixedSchedule)
            }
            "after_completion"
            | "aftercompletion"
            | "defer_after_completion"
            | "deferaftercompletion"
            | "completion" => Some(Self::AfterCompletion),
            _ => None,
        }
    }
}

/// UI-level repeat interval unit (`天 | 周 | 月 | 年`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RepeatUnitUi {
    #[default]
    Days,
    Weeks,
    Months,
    Years,
}

impl RepeatUnitUi {
    /// All units in display order.
    pub const ALL: [Self; 4] = [Self::Days, Self::Weeks, Self::Months, Self::Years];

    /// Compact Simplified Chinese button label.
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Days => "天",
            Self::Weeks => "周",
            Self::Months => "月",
            Self::Years => "年",
        }
    }

    /// Natural Simplified Chinese unit used in full sentences (e.g. `每 2 个月`).
    pub const fn sentence_unit(self) -> &'static str {
        match self {
            Self::Days => "天",
            Self::Weeks => "周",
            Self::Months => "个月",
            Self::Years => "年",
        }
    }

    /// Canonical wire string for JSON serialization.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Days => "days",
            Self::Weeks => "weeks",
            Self::Months => "months",
            Self::Years => "years",
        }
    }

    /// Parses singular or plural unit names (case-insensitive).
    pub fn from_str_loose(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "day" | "days" | "daily" => Some(Self::Days),
            "week" | "weeks" | "weekly" => Some(Self::Weeks),
            "month" | "months" | "monthly" => Some(Self::Months),
            "year" | "years" | "yearly" | "annual" => Some(Self::Years),
            _ => None,
        }
    }
}

/// Compact 7-bit Monday-first weekday multi-selection bitset (`Mon` = bit 0 .. `Sun` = bit 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct WeekdaySet(u8);

impl WeekdaySet {
    /// Empty weekday selection (falls back to anchor schedule's weekday when repeating weekly).
    pub const EMPTY: Self = Self(0);

    /// Creates a bitset containing a single weekday.
    pub const fn single(day: Weekday) -> Self {
        Self(Self::bit(day))
    }

    /// Creates a bitset from any iterator of [`Weekday`]s.
    pub fn from_weekdays(days: impl IntoIterator<Item = Weekday>) -> Self {
        let mut set = Self::EMPTY;
        for day in days {
            set.insert(day);
        }
        set
    }

    /// Returns the underlying 7-bit mask (`Mon` = bit 0 .. `Sun` = bit 6).
    pub const fn bits(self) -> u8 {
        self.0 & 0x7F
    }

    /// Reconstructs a [`WeekdaySet`] from a raw 7-bit mask.
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits & 0x7F)
    }

    /// Returns `true` when `day` is selected.
    pub const fn contains(self, day: Weekday) -> bool {
        (self.0 & Self::bit(day)) != 0
    }

    /// Inserts `day` into the selection.
    pub fn insert(&mut self, day: Weekday) {
        self.0 |= Self::bit(day);
    }

    /// Removes `day` from the selection.
    pub fn remove(&mut self, day: Weekday) {
        self.0 &= !Self::bit(day);
    }

    /// Toggles `day` in the selection.
    pub fn toggle(&mut self, day: Weekday) {
        self.0 ^= Self::bit(day);
    }

    /// Toggles `day` while ensuring at least one day stays selected when removing the sole active
    /// weekday. Returns `true` if the set actually changed.
    pub fn toggle_keeping_at_least_one(&mut self, day: Weekday) -> bool {
        if self.contains(day) {
            if self.count() <= 1 {
                return false;
            }
            self.remove(day);
            true
        } else {
            self.insert(day);
            true
        }
    }

    /// Number of selected weekdays (`0..=7`).
    pub const fn count(self) -> usize {
        self.bits().count_ones() as usize
    }

    /// Returns `true` when no weekday is explicitly selected.
    pub const fn is_empty(self) -> bool {
        self.bits() == 0
    }

    /// Returns selected weekdays sorted in Monday-first order (`Mon..=Sun`).
    pub fn to_vec(self) -> Vec<Weekday> {
        ALL_WEEKDAYS
            .into_iter()
            .filter(|&d| self.contains(d))
            .collect()
    }

    const fn bit(day: Weekday) -> u8 {
        match day {
            Weekday::Mon => 1 << 0,
            Weekday::Tue => 1 << 1,
            Weekday::Wed => 1 << 2,
            Weekday::Thu => 1 << 3,
            Weekday::Fri => 1 << 4,
            Weekday::Sat => 1 << 5,
            Weekday::Sun => 1 << 6,
        }
    }
}

const fn repeat_weekday_to_chrono(day: RepeatWeekday) -> Weekday {
    match day {
        RepeatWeekday::Mon => Weekday::Mon,
        RepeatWeekday::Tue => Weekday::Tue,
        RepeatWeekday::Wed => Weekday::Wed,
        RepeatWeekday::Thu => Weekday::Thu,
        RepeatWeekday::Fri => Weekday::Fri,
        RepeatWeekday::Sat => Weekday::Sat,
        RepeatWeekday::Sun => Weekday::Sun,
    }
}

/// Compact single-character Simplified Chinese weekday label (`一`..`日`).
pub const fn weekday_char_label(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "一",
        Weekday::Tue => "二",
        Weekday::Wed => "三",
        Weekday::Thu => "四",
        Weekday::Fri => "五",
        Weekday::Sat => "六",
        Weekday::Sun => "日",
    }
}

/// Full Simplified Chinese weekday name (`周一`..`周日`).
pub const fn weekday_full_label(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "周一",
        Weekday::Tue => "周二",
        Weekday::Wed => "周三",
        Weekday::Thu => "周四",
        Weekday::Fri => "周五",
        Weekday::Sat => "周六",
        Weekday::Sun => "周日",
    }
}

/// Canonical 3-letter lowercase JSON token for [`Weekday`].
pub const fn weekday_wire_str(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "mon",
        Weekday::Tue => "tue",
        Weekday::Wed => "wed",
        Weekday::Thu => "thu",
        Weekday::Fri => "fri",
        Weekday::Sat => "sat",
        Weekday::Sun => "sun",
    }
}

/// Parses a weekday token (`mon`/`monday`/`1` .. `sun`/`sunday`/`7`/`0`).
pub fn parse_weekday_loose(raw: &str) -> Option<Weekday> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "mon" | "monday" | "1" | "周一" | "一" => Some(Weekday::Mon),
        "tue" | "tues" | "tuesday" | "2" | "周二" | "二" => Some(Weekday::Tue),
        "wed" | "wednesday" | "3" | "周三" | "三" => Some(Weekday::Wed),
        "thu" | "thur" | "thurs" | "thursday" | "4" | "周四" | "四" => Some(Weekday::Thu),
        "fri" | "friday" | "5" | "周五" | "五" => Some(Weekday::Fri),
        "sat" | "saturday" | "6" | "周六" | "六" => Some(Weekday::Sat),
        "sun" | "sunday" | "7" | "0" | "周日" | "日" => Some(Weekday::Sun),
        _ => None,
    }
}

/// UI-level repeat termination mode (`永不 | 次数 | 截止日`, `OPT-22`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RepeatEndModeUi {
    #[default]
    Never,
    AfterCount,
    UntilDate,
}

impl RepeatEndModeUi {
    pub const ALL: [Self; 3] = [Self::Never, Self::AfterCount, Self::UntilDate];

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Never => "永不",
            Self::AfterCount => "次数",
            Self::UntilDate => "截止日",
        }
    }
}

/// Normalized active repeat rule value emitted by [`render_repeat_inspector_card`] and formatted
/// by [`format_repeat_summary`] / [`render_repeat_chip`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RepeatRuleSpec {
    /// Repeat scheduling mode (`FixedSchedule` or `AfterCompletion`; `None` represents no rule).
    pub mode: RepeatModeUi,
    /// Positive repeat interval clamped to `1..=999`.
    pub interval: u32,
    /// Interval unit (`Days`, `Weeks`, `Months`, `Years`).
    pub unit: RepeatUnitUi,
    /// Multi-selected weekdays when `unit == RepeatUnitUi::Weeks`.
    pub weekdays: WeekdaySet,
    /// Pin monthly occurrences to the last calendar day of the month (prevents 31st drift).
    pub month_end: bool,
    /// Optional day-of-month anchor (`1..=31`) preserved across `Months` / `Years` edits
    /// so short months (e.g. Jan 30 -> Feb 28) never lose their original day anchor.
    pub anchor_day: Option<u8>,
    /// Optional termination condition (`RemainingOccurrences` / `UntilDate`, `OPT-22`).
    pub end_condition: Option<RepeatEndCondition>,
    /// Overdue anti-storm catch-up toggle (`true` by default; `false` steps `+1` cycle at a time).
    pub catch_up_automatically: bool,
}

impl Default for RepeatRuleSpec {
    fn default() -> Self {
        Self {
            mode: RepeatModeUi::FixedSchedule,
            interval: 1,
            unit: RepeatUnitUi::Days,
            weekdays: WeekdaySet::EMPTY,
            month_end: false,
            anchor_day: None,
            end_condition: None,
            catch_up_automatically: true,
        }
    }
}

impl RepeatRuleSpec {
    /// Constructs a normalized [`RepeatRuleSpec`], clamping `interval` to `1..=999` and clearing
    /// unit-irrelevant flags (`weekdays` outside `Weeks`, `month_end` outside `Months`).
    pub fn normalized(
        mode: RepeatModeUi,
        interval: u32,
        unit: RepeatUnitUi,
        weekdays: WeekdaySet,
        month_end: bool,
    ) -> Self {
        let anchor_day = if mode != RepeatModeUi::None && unit == RepeatUnitUi::Months && month_end
        {
            Some(31)
        } else {
            None
        };
        Self::normalized_with_anchor_day(mode, interval, unit, weekdays, month_end, anchor_day)
    }

    /// Constructs a normalized [`RepeatRuleSpec`] while preserving a valid `anchor_day` (`1..=31`)
    /// for `Months` and `Years` rules and clearing it for `Days`, `Weeks`, or `RepeatModeUi::None`.
    pub fn normalized_with_anchor_day(
        mode: RepeatModeUi,
        interval: u32,
        unit: RepeatUnitUi,
        weekdays: WeekdaySet,
        month_end: bool,
        anchor_day: Option<u8>,
    ) -> Self {
        Self::normalized_full(
            mode, interval, unit, weekdays, month_end, anchor_day, None, true,
        )
    }

    /// Constructs a normalized [`RepeatRuleSpec`] including `end_condition` and
    /// `catch_up_automatically` (`OPT-22`).
    #[allow(clippy::too_many_arguments)]
    pub fn normalized_full(
        mode: RepeatModeUi,
        interval: u32,
        unit: RepeatUnitUi,
        weekdays: WeekdaySet,
        month_end: bool,
        anchor_day: Option<u8>,
        end_condition: Option<RepeatEndCondition>,
        catch_up_automatically: bool,
    ) -> Self {
        let valid_anchor_day = anchor_day.filter(|day| (1..=31).contains(day));
        let resolved_month_end = mode != RepeatModeUi::None
            && unit == RepeatUnitUi::Months
            && (month_end || valid_anchor_day == Some(31));
        let resolved_anchor_day = if mode == RepeatModeUi::None {
            None
        } else {
            match unit {
                RepeatUnitUi::Months => {
                    if resolved_month_end {
                        Some(31)
                    } else {
                        valid_anchor_day
                    }
                }
                RepeatUnitUi::Years => valid_anchor_day,
                RepeatUnitUi::Days | RepeatUnitUi::Weeks => None,
            }
        };
        let resolved_end = if mode == RepeatModeUi::None {
            None
        } else {
            end_condition
        };
        let resolved_catch_up = if mode == RepeatModeUi::None {
            true
        } else {
            catch_up_automatically
        };
        Self {
            mode,
            interval: interval.clamp(REPEAT_INTERVAL_MIN, REPEAT_INTERVAL_MAX),
            unit,
            weekdays: if mode != RepeatModeUi::None && unit == RepeatUnitUi::Weeks {
                weekdays
            } else {
                WeekdaySet::EMPTY
            },
            month_end: resolved_month_end,
            anchor_day: resolved_anchor_day,
            end_condition: resolved_end,
            catch_up_automatically: resolved_catch_up,
        }
    }

    /// Returns a copy of this spec with `anchor_day` updated and re-normalized.
    pub fn with_anchor_day(self, anchor_day: Option<u8>) -> Self {
        let valid_anchor_day = anchor_day.filter(|day| (1..=31).contains(day));
        let month_end = self.unit == RepeatUnitUi::Months && valid_anchor_day == Some(31);
        Self::normalized_full(
            self.mode,
            self.interval,
            self.unit,
            self.weekdays,
            month_end,
            valid_anchor_day,
            self.end_condition,
            self.catch_up_automatically,
        )
    }

    /// Returns a copy of this spec with `end_condition` updated (`OPT-22`).
    pub fn with_end_condition(mut self, end_condition: Option<RepeatEndCondition>) -> Self {
        self.end_condition = if self.mode == RepeatModeUi::None {
            None
        } else {
            end_condition
        };
        self
    }

    /// Returns a copy of this spec with `catch_up_automatically` updated (`OPT-22`).
    pub fn with_catch_up_automatically(mut self, catch_up_automatically: bool) -> Self {
        self.catch_up_automatically = if self.mode == RepeatModeUi::None {
            true
        } else {
            catch_up_automatically
        };
        self
    }

    /// Returns the preserved day-of-month anchor (`1..=31`) for `Months` / `Years` rules.
    pub const fn anchor_day(&self) -> Option<u8> {
        self.anchor_day
    }

    /// Converts a domain [`fovea_core::RepeatRule`] losslessly into a [`RepeatRuleSpec`].
    pub fn from_core_rule(rule: &RepeatRule) -> Self {
        let mode = match rule.anchor {
            RepeatAnchor::FixedSchedule => RepeatModeUi::FixedSchedule,
            RepeatAnchor::AfterCompletion => RepeatModeUi::AfterCompletion,
        };
        let unit = match rule.unit {
            RepeatUnit::Days => RepeatUnitUi::Days,
            RepeatUnit::Weeks => RepeatUnitUi::Weeks,
            RepeatUnit::Months => RepeatUnitUi::Months,
            RepeatUnit::Years => RepeatUnitUi::Years,
        };
        let weekdays = if unit == RepeatUnitUi::Weeks {
            WeekdaySet::from_weekdays(rule.weekdays.iter().copied().map(repeat_weekday_to_chrono))
        } else {
            WeekdaySet::EMPTY
        };
        let month_end = unit == RepeatUnitUi::Months && rule.anchor_day == Some(31);
        Self::normalized_full(
            mode,
            rule.interval,
            unit,
            weekdays,
            month_end,
            rule.anchor_day,
            rule.end_condition,
            rule.catch_up_automatically,
        )
    }

    /// Converts this UI [`RepeatRuleSpec`] losslessly into a validated [`fovea_core::RepeatRule`],
    /// returning `Ok(None)` when `mode == RepeatModeUi::None`.
    pub fn to_core_rule(&self) -> Result<Option<RepeatRule>, String> {
        let anchor = match self.mode {
            RepeatModeUi::None => return Ok(None),
            RepeatModeUi::FixedSchedule => RepeatAnchor::FixedSchedule,
            RepeatModeUi::AfterCompletion => RepeatAnchor::AfterCompletion,
        };
        let unit = match self.unit {
            RepeatUnitUi::Days => RepeatUnit::Days,
            RepeatUnitUi::Weeks => RepeatUnit::Weeks,
            RepeatUnitUi::Months => RepeatUnit::Months,
            RepeatUnitUi::Years => RepeatUnit::Years,
        };
        let interval = self
            .interval
            .clamp(REPEAT_INTERVAL_MIN, REPEAT_INTERVAL_MAX);
        let weekdays = if unit == RepeatUnit::Weeks {
            self.weekdays
                .to_vec()
                .into_iter()
                .map(RepeatWeekday::from_chrono)
                .collect()
        } else {
            Vec::new()
        };
        let anchor_day = match unit {
            RepeatUnit::Months if self.month_end => Some(31),
            RepeatUnit::Months | RepeatUnit::Years => {
                self.anchor_day.filter(|day| (1..=31).contains(day))
            }
            RepeatUnit::Days | RepeatUnit::Weeks => None,
        };
        RepeatRule {
            anchor,
            unit,
            interval,
            weekdays,
            anchor_day,
            end_condition: self.end_condition,
            catch_up_automatically: self.catch_up_automatically,
        }
        .normalized()
        .map(Some)
        .map_err(|err| format!("重复规则无效：{err}"))
    }

    /// Serializes this rule to a compact, deterministic JSON string compatible with
    /// `tasks.repeat_rule`. Returns `None` when `mode == RepeatModeUi::None`.
    pub fn to_json_string(&self) -> Option<String> {
        if self.mode == RepeatModeUi::None {
            return None;
        }
        let interval = self
            .interval
            .clamp(REPEAT_INTERVAL_MIN, REPEAT_INTERVAL_MAX);
        let mut out = format!(
            "{{\"mode\":\"{}\",\"interval\":{},\"unit\":\"{}\"",
            self.mode.as_str(),
            interval,
            self.unit.as_str()
        );
        if self.unit == RepeatUnitUi::Weeks && !self.weekdays.is_empty() {
            out.push_str(",\"weekdays\":[");
            for (idx, day) in self.weekdays.to_vec().into_iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push('"');
                out.push_str(weekday_wire_str(day));
                out.push('"');
            }
            out.push(']');
        }
        if self.unit == RepeatUnitUi::Months {
            out.push_str(",\"month_end\":");
            out.push_str(if self.month_end { "true" } else { "false" });
        }
        if matches!(self.unit, RepeatUnitUi::Months | RepeatUnitUi::Years)
            && let Some(day) = self.anchor_day.filter(|day| (1..=31).contains(day))
            && !(self.unit == RepeatUnitUi::Months && self.month_end && day == 31)
        {
            out.push_str(",\"anchor_day\":");
            out.push_str(&day.to_string());
        }
        if !self.catch_up_automatically {
            out.push_str(",\"catch_up_automatically\":false");
        }
        if let Some(cond) = self.end_condition {
            match cond {
                RepeatEndCondition::RemainingOccurrences(n) => {
                    out.push_str(&format!(",\"remaining_occurrences\":{n}"));
                }
                RepeatEndCondition::UntilDate(date) => {
                    out.push_str(&format!(",\"until_date\":\"{}\"", date.format("%Y-%m-%d")));
                }
            }
        }
        out.push('}');
        Some(out)
    }

    /// Parses a JSON repeat rule string (tolerating both `snake_case` and `camelCase` field names).
    pub fn from_json_str(raw: &str) -> Result<Option<Self>, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "null" {
            return Ok(None);
        }
        if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
            return Err("重复规则 JSON 必须是对象格式".to_string());
        }

        let mut mode: Option<RepeatModeUi> = None;
        let mut interval: u32 = 1;
        let mut unit: Option<RepeatUnitUi> = None;
        let mut weekdays = WeekdaySet::EMPTY;
        let mut month_end = false;
        let mut anchor_day: Option<u8> = None;
        let mut end_condition: Option<RepeatEndCondition> = None;
        let mut catch_up_automatically = true;

        let inner = &trimmed[1..trimmed.len() - 1];
        for entry in split_top_level_json(inner) {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            let Some((raw_key, raw_val)) = split_json_kv(entry) else {
                return Err(format!("无法解析重复规则字段：{entry}"));
            };
            let key = unquote_json_string(raw_key)
                .ok_or_else(|| format!("重复规则字段名格式无效：{raw_key}"))?;
            let val = raw_val.trim();

            match key.as_str() {
                "mode" | "repeatMode" | "repeat_mode" | "method" | "anchor" => {
                    let s = unquote_json_string(val)
                        .ok_or_else(|| format!("重复模式值必须是字符串：{val}"))?;
                    mode = Some(
                        RepeatModeUi::from_str_loose(&s)
                            .ok_or_else(|| format!("未知重复模式：{s}"))?,
                    );
                }
                "interval" | "every" | "step" => {
                    let parsed = val
                        .parse::<u32>()
                        .map_err(|_| format!("重复间隔必须是正整数：{val}"))?;
                    if !(REPEAT_INTERVAL_MIN..=REPEAT_INTERVAL_MAX).contains(&parsed) {
                        return Err(format!(
                            "重复间隔需在 {REPEAT_INTERVAL_MIN}..={REPEAT_INTERVAL_MAX} 之间：{parsed}"
                        ));
                    }
                    interval = parsed;
                }
                "unit" | "frequency" | "freq" => {
                    let s = unquote_json_string(val)
                        .ok_or_else(|| format!("重复单位值必须是字符串：{val}"))?;
                    unit = Some(
                        RepeatUnitUi::from_str_loose(&s)
                            .ok_or_else(|| format!("未知重复单位：{s}"))?,
                    );
                }
                "weekdays" | "daysOfWeek" | "days_of_week" => {
                    if val == "null" {
                        weekdays = WeekdaySet::EMPTY;
                    } else if val.starts_with('[') && val.ends_with(']') {
                        let arr_inner = &val[1..val.len() - 1];
                        let mut parsed_days = WeekdaySet::EMPTY;
                        for item in split_top_level_json(arr_inner) {
                            let item = item.trim();
                            if item.is_empty() {
                                continue;
                            }
                            let token =
                                unquote_json_string(item).unwrap_or_else(|| item.to_string());
                            let wd = parse_weekday_loose(&token)
                                .ok_or_else(|| format!("未知星期标识：{token}"))?;
                            parsed_days.insert(wd);
                        }
                        weekdays = parsed_days;
                    } else {
                        return Err(format!("weekdays 必须是数组：{val}"));
                    }
                }
                "month_end" | "monthEnd" | "last_day_of_month" | "lastDayOfMonth"
                | "pin_month_end" | "pinMonthEnd" | "end_of_month" => match val {
                    "true" => month_end = true,
                    "false" | "null" => month_end = false,
                    _ => return Err(format!("month_end 必须是布尔值：{val}")),
                },
                "anchor_day" | "anchorDay" => {
                    if val == "null" {
                        anchor_day = None;
                    } else {
                        let parsed = val
                            .parse::<u8>()
                            .map_err(|_| format!("anchor_day 必须是 1..=31 的整数：{val}"))?;
                        if !(1..=31).contains(&parsed) {
                            return Err(format!("anchor_day 需在 1..=31 之间：{parsed}"));
                        }
                        anchor_day = Some(parsed);
                    }
                }
                "catch_up_automatically" | "catchUpAutomatically" => match val {
                    "true" | "null" => catch_up_automatically = true,
                    "false" => catch_up_automatically = false,
                    _ => return Err(format!("catch_up_automatically 必须是布尔值：{val}")),
                },
                "remaining_occurrences" | "remainingOccurrences" => {
                    if val != "null" {
                        let parsed = val
                            .parse::<u32>()
                            .map_err(|_| format!("remaining_occurrences 必须是非负整数：{val}"))?;
                        end_condition = Some(RepeatEndCondition::RemainingOccurrences(parsed));
                    }
                }
                "until_date" | "untilDate" => {
                    if val != "null" {
                        let s = unquote_json_string(val)
                            .ok_or_else(|| format!("until_date 必须是日期字符串：{val}"))?;
                        let d = NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d")
                            .map_err(|_| format!("until_date 格式无效：{s}"))?;
                        end_condition = Some(RepeatEndCondition::UntilDate(d));
                    }
                }
                "end_condition" | "endCondition" => {
                    if val == "null" {
                        end_condition = None;
                    } else if let Some(obj) =
                        val.strip_prefix('{').and_then(|s| s.strip_suffix('}'))
                    {
                        let mut parsed_cond = None;
                        for sub in split_top_level_json(obj) {
                            let Some((sk_raw, sv_raw)) = split_json_kv(sub.trim()) else {
                                continue;
                            };
                            let Some(sk) = unquote_json_string(sk_raw) else {
                                continue;
                            };
                            let sv = sv_raw.trim();
                            match sk.as_str() {
                                "remaining_occurrences" | "remainingOccurrences" => {
                                    let n = sv.parse::<u32>().map_err(|_| {
                                        format!("end_condition.remaining_occurrences 无效：{sv}")
                                    })?;
                                    parsed_cond = Some(RepeatEndCondition::RemainingOccurrences(n));
                                }
                                "until_date" | "untilDate" => {
                                    let s = unquote_json_string(sv).ok_or_else(|| {
                                        format!("end_condition.until_date 无效：{sv}")
                                    })?;
                                    let d = NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d")
                                        .map_err(|_| {
                                            format!("end_condition.until_date 日期格式无效：{s}")
                                        })?;
                                    parsed_cond = Some(RepeatEndCondition::UntilDate(d));
                                }
                                _ => {}
                            }
                        }
                        if parsed_cond.is_none() {
                            return Err(format!("end_condition 格式无效：{val}"));
                        }
                        end_condition = parsed_cond;
                    } else {
                        return Err(format!("end_condition 格式无效：{val}"));
                    }
                }
                _ => {
                    // Forward-compatible: ignore unknown extension fields from future schema versions.
                }
            }
        }

        let resolved_mode = mode.unwrap_or(RepeatModeUi::FixedSchedule);
        if resolved_mode == RepeatModeUi::None {
            return Ok(None);
        }
        let resolved_unit = unit.ok_or_else(|| "重复规则缺少 unit 字段".to_string())?;
        Ok(Some(Self::normalized_full(
            resolved_mode,
            interval,
            resolved_unit,
            weekdays,
            month_end,
            anchor_day,
            end_condition,
            catch_up_automatically,
        )))
    }
}

/// Deferred UI action emitted by [`render_repeat_inspector_card`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepeatUiAction {
    /// Apply or update the active repeat rule.
    ChangeRule(RepeatRuleSpec),
    /// Clear the task's repeat rule (set to non-repeating).
    ClearRule,
    /// Skip the current occurrence of an existing repeating task without marking it completed.
    SkipCurrentOccurrence,
    /// Friendly Simplified Chinese validation error (e.g. out-of-range manual interval input).
    ReportValidationError(String),
}

/// In-memory draft state for the repeat inspector card (zero SQLite I/O during typing/rendering).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepeatDraftState {
    /// Currently bound task ID (used to avoid clobbering unsaved edits on unchanged tasks).
    pub task_id: Option<Uuid>,
    /// Selected repeat mode (`None`, `FixedSchedule`, `AfterCompletion`).
    pub mode: RepeatModeUi,
    /// Numeric repeat interval (`1..=999`).
    pub interval: u32,
    /// Live editable text buffer bound to the interval `TextInput`.
    pub interval_text: String,
    /// Whether the interval `TextInput` held focus on the previous frame.
    pub interval_was_focused: bool,
    /// Selected interval unit (`Days`, `Weeks`, `Months`, `Years`).
    pub unit: RepeatUnitUi,
    /// Multi-selected weekdays when `unit == RepeatUnitUi::Weeks`.
    pub weekdays: WeekdaySet,
    /// Monthly "last day of month" alignment toggle (`unit == RepeatUnitUi::Months`).
    pub month_end: bool,
    /// Preserved day-of-month anchor (`1..=31`) for `Months` / `Years` rules so editing
    /// interval or mode after a short month (e.g. Jan 30 -> Feb 28) never loses the anchor day.
    pub anchor_day: Option<u8>,
    /// Whether overdue `FixedSchedule` occurrences jump automatically to the next future period (`OPT-22`).
    pub catch_up_automatically: bool,
    /// Selected end condition mode (`Never`, `AfterCount`, `UntilDate`, `OPT-22`).
    pub end_mode: RepeatEndModeUi,
    /// Remaining occurrences count when `end_mode == RepeatEndModeUi::AfterCount` (`1..=999`).
    pub end_count: u32,
    /// Editable text buffer for `end_count`.
    pub end_count_text: String,
    /// Focus tracker for `end_count_text`.
    pub end_count_was_focused: bool,
    /// Inclusive end date when `end_mode == RepeatEndModeUi::UntilDate`.
    pub end_date: Option<NaiveDate>,
    /// Editable text buffer for `end_date` (`YYYY-MM-DD` or natural language).
    pub end_date_text: String,
    /// Focus tracker for `end_date_text`.
    pub end_date_was_focused: bool,
    /// Whether the inspected task already has a persisted repeat rule (enables `跳过本次` & `清除重复`).
    pub has_persisted_rule: bool,
    /// Optional fallback weekday derived from the task's current due/defer date.
    pub anchor_weekday: Option<Weekday>,
}

impl Default for RepeatDraftState {
    fn default() -> Self {
        Self {
            task_id: None,
            mode: RepeatModeUi::None,
            interval: 1,
            interval_text: "1".to_string(),
            interval_was_focused: false,
            unit: RepeatUnitUi::Days,
            weekdays: WeekdaySet::EMPTY,
            month_end: false,
            anchor_day: None,
            catch_up_automatically: true,
            end_mode: RepeatEndModeUi::Never,
            end_count: 5,
            end_count_text: "5".to_string(),
            end_count_was_focused: false,
            end_date: None,
            end_date_text: String::new(),
            end_date_was_focused: false,
            has_persisted_rule: false,
            anchor_weekday: None,
        }
    }
}

impl RepeatDraftState {
    /// Returns `true` when any text input inside the repeat card held focus on the previous frame.
    pub const fn has_focused_input(&self) -> bool {
        self.interval_was_focused || self.end_count_was_focused || self.end_date_was_focused
    }

    /// Clears all text input focus flags on this repeat draft.
    pub fn clear_focus_flags(&mut self) {
        self.interval_was_focused = false;
        self.end_count_was_focused = false;
        self.end_date_was_focused = false;
    }

    /// Builds a draft state initialized from an optional persisted [`RepeatRuleSpec`].
    pub fn from_rule(
        task_id: Option<Uuid>,
        rule: Option<RepeatRuleSpec>,
        anchor_weekday: Option<Weekday>,
    ) -> Self {
        let mut draft = Self {
            task_id,
            anchor_weekday,
            ..Self::default()
        };
        draft.apply_persisted_rule(rule);
        draft
    }

    /// Builds a draft state directly from an optional domain [`fovea_core::RepeatRule`],
    /// preserving `anchor_day`, `end_condition`, and `catch_up_automatically` losslessly.
    pub fn from_core_rule(
        task_id: Option<Uuid>,
        rule: Option<&RepeatRule>,
        anchor_weekday: Option<Weekday>,
    ) -> Self {
        Self::from_rule(
            task_id,
            rule.map(RepeatRuleSpec::from_core_rule),
            anchor_weekday,
        )
    }

    /// Builds a draft state by parsing an optional `tasks.repeat_rule` JSON string.
    pub fn from_json(
        task_id: Option<Uuid>,
        repeat_rule_json: Option<&str>,
        anchor_weekday: Option<Weekday>,
    ) -> Result<Self, String> {
        let parsed = match repeat_rule_json {
            Some(raw) => RepeatRuleSpec::from_json_str(raw)?,
            None => None,
        };
        Ok(Self::from_rule(task_id, parsed, anchor_weekday))
    }

    /// Returns a copy of this draft with `anchor_day` set (respecting active mode/unit bounds).
    pub fn with_anchor_day(mut self, anchor_day: Option<u8>) -> Self {
        self.set_anchor_day(anchor_day);
        self
    }

    /// Sets `anchor_day` on this draft, normalizing it against the current `mode` and `unit`:
    /// - `Months` / `Years`: keeps valid `1..=31` (`Months` with `Some(31)` also syncs `month_end`).
    /// - `Days` / `Weeks` or `RepeatModeUi::None`: clears `anchor_day` to `None`.
    pub fn set_anchor_day(&mut self, anchor_day: Option<u8>) {
        if self.mode == RepeatModeUi::None {
            self.month_end = false;
            self.anchor_day = None;
            return;
        }
        let valid = anchor_day.filter(|day| (1..=31).contains(day));
        match self.unit {
            RepeatUnitUi::Months => {
                self.month_end = valid == Some(31);
                self.anchor_day = valid;
            }
            RepeatUnitUi::Years => {
                self.month_end = false;
                self.anchor_day = valid;
            }
            RepeatUnitUi::Days | RepeatUnitUi::Weeks => {
                self.month_end = false;
                self.anchor_day = None;
            }
        }
    }

    /// Returns the preserved day-of-month anchor (`1..=31`) when applicable (`Months` / `Years`).
    pub const fn anchor_day(&self) -> Option<u8> {
        if matches!(self.mode, RepeatModeUi::None) {
            return None;
        }
        match self.unit {
            RepeatUnitUi::Months if self.month_end => Some(31),
            RepeatUnitUi::Months | RepeatUnitUi::Years => self.anchor_day,
            RepeatUnitUi::Days | RepeatUnitUi::Weeks => None,
        }
    }

    /// Synchronizes draft state with a newly selected or updated task without clobbering an
    /// actively focused text input for the same task.
    pub fn sync_from_rule(
        &mut self,
        task_id: Uuid,
        rule: Option<RepeatRuleSpec>,
        anchor_weekday: Option<Weekday>,
    ) {
        self.anchor_weekday = anchor_weekday;
        if self.task_id != Some(task_id) {
            self.task_id = Some(task_id);
            self.clear_focus_flags();
            self.apply_persisted_rule(rule);
            return;
        }
        if !self.has_focused_input() {
            self.apply_persisted_rule(rule);
        }
    }

    /// Returns the active [`RepeatEndCondition`] derived from this draft's end-mode fields.
    pub fn current_end_condition(&self) -> Option<RepeatEndCondition> {
        if self.mode == RepeatModeUi::None {
            return None;
        }
        match self.end_mode {
            RepeatEndModeUi::Never => None,
            RepeatEndModeUi::AfterCount => Some(RepeatEndCondition::RemainingOccurrences(
                self.end_count
                    .clamp(REPEAT_INTERVAL_MIN, REPEAT_INTERVAL_MAX),
            )),
            RepeatEndModeUi::UntilDate => self.end_date.map(RepeatEndCondition::UntilDate),
        }
    }

    /// Returns the normalized active [`RepeatRuleSpec`], or `None` when `mode == RepeatModeUi::None`.
    pub fn current_rule(&self) -> Option<RepeatRuleSpec> {
        if self.mode == RepeatModeUi::None {
            return None;
        }
        Some(RepeatRuleSpec::normalized_full(
            self.mode,
            self.interval,
            self.unit,
            self.weekdays,
            self.month_end,
            self.anchor_day,
            self.current_end_condition(),
            self.catch_up_automatically,
        ))
    }

    /// Converts this draft losslessly into a validated domain [`fovea_core::RepeatRule`],
    /// preserving any existing `anchor_day` and only applying `fallback_anchor_day` when a
    /// `Months` / `Years` draft has no explicit anchor yet.
    pub fn to_core_rule(
        &self,
        fallback_anchor_day: Option<u8>,
    ) -> Result<Option<RepeatRule>, String> {
        draft_to_core_rule(self, fallback_anchor_day)
    }

    /// Serializes the active rule to a JSON string (`None` when non-repeating).
    pub fn to_json_string(&self) -> Option<String> {
        self.current_rule().and_then(|r| r.to_json_string())
    }

    fn apply_persisted_rule(&mut self, rule: Option<RepeatRuleSpec>) {
        match rule.filter(|r| r.mode != RepeatModeUi::None) {
            Some(spec) => {
                let normalized = RepeatRuleSpec::normalized_full(
                    spec.mode,
                    spec.interval,
                    spec.unit,
                    spec.weekdays,
                    spec.month_end,
                    spec.anchor_day,
                    spec.end_condition,
                    spec.catch_up_automatically,
                );
                self.mode = normalized.mode;
                self.interval = normalized.interval;
                self.interval_text = self.interval.to_string();
                self.unit = normalized.unit;
                self.weekdays = normalized.weekdays;
                self.month_end = normalized.month_end;
                self.anchor_day = normalized.anchor_day;
                self.catch_up_automatically = normalized.catch_up_automatically;
                match normalized.end_condition {
                    None => {
                        self.end_mode = RepeatEndModeUi::Never;
                    }
                    Some(RepeatEndCondition::RemainingOccurrences(n)) => {
                        self.end_mode = RepeatEndModeUi::AfterCount;
                        self.end_count = n.clamp(REPEAT_INTERVAL_MIN, REPEAT_INTERVAL_MAX);
                        self.end_count_text = self.end_count.to_string();
                    }
                    Some(RepeatEndCondition::UntilDate(date)) => {
                        self.end_mode = RepeatEndModeUi::UntilDate;
                        self.end_date = Some(date);
                        self.end_date_text = date.format("%Y-%m-%d").to_string();
                    }
                }
                self.has_persisted_rule = true;
            }
            None => {
                self.mode = RepeatModeUi::None;
                self.interval = 1;
                self.interval_text = "1".to_string();
                self.unit = RepeatUnitUi::Days;
                self.weekdays = WeekdaySet::EMPTY;
                self.month_end = false;
                self.anchor_day = None;
                self.catch_up_automatically = true;
                self.end_mode = RepeatEndModeUi::Never;
                self.end_count = 5;
                self.end_count_text = "5".to_string();
                self.end_date = None;
                self.end_date_text.clear();
                self.has_persisted_rule = false;
            }
        }
    }
}

/// Constructs a [`RepeatDraftState`] losslessly from an optional domain [`fovea_core::RepeatRule`],
/// preserving `anchor_day` across `Months` / `Years` edits.
pub fn draft_from_core_rule(rule: Option<&RepeatRule>) -> RepeatDraftState {
    RepeatDraftState::from_core_rule(None, rule, None)
}

/// Converts a [`RepeatDraftState`] losslessly into a validated domain [`fovea_core::RepeatRule`].
///
/// Any `anchor_day` already stored on `draft` (or implied by `month_end`) is always preserved;
/// `fallback_anchor_day` is only applied when `unit` is `Months` or `Years` and `draft` does not
/// yet carry an `anchor_day`. For `Days` / `Weeks`, `anchor_day` is always cleared to `None`.
pub fn draft_to_core_rule(
    draft: &RepeatDraftState,
    fallback_anchor_day: Option<u8>,
) -> Result<Option<RepeatRule>, String> {
    let Some(spec) = draft.current_rule() else {
        return Ok(None);
    };
    let Some(mut rule) = spec.to_core_rule()? else {
        return Ok(None);
    };
    if matches!(rule.unit, RepeatUnit::Months | RepeatUnit::Years) && rule.anchor_day.is_none() {
        rule.anchor_day = fallback_anchor_day.filter(|day| (1..=31).contains(day));
    }
    rule.normalized()
        .map(Some)
        .map_err(|err| format!("重复规则无效：{err}"))
}

/// Parses a user-typed interval string into a valid integer within `1..=999`.
pub fn parse_repeat_interval_input(raw: &str) -> Result<u32, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "重复间隔不能为空，请输入 {REPEAT_INTERVAL_MIN} 至 {REPEAT_INTERVAL_MAX} 的正整数。"
        ));
    }
    let parsed = trimmed.parse::<u32>().map_err(|_| {
        format!(
            "重复间隔格式无效，请输入 {REPEAT_INTERVAL_MIN} 至 {REPEAT_INTERVAL_MAX} 的正整数。"
        )
    })?;
    if !(REPEAT_INTERVAL_MIN..=REPEAT_INTERVAL_MAX).contains(&parsed) {
        return Err(format!(
            "重复间隔需在 {REPEAT_INTERVAL_MIN} 至 {REPEAT_INTERVAL_MAX} 之间。"
        ));
    }
    Ok(parsed)
}

/// Formats a human-readable Simplified Chinese description of a repeat rule.
///
/// Examples:
/// - `每 1 周（周一、周四）· 按计划排期`
/// - `每 1 个月（月末最后一天）· 按计划排期`
/// - `完成后每 3 天`
/// - `不重复`
pub fn format_repeat_summary(rule: Option<&RepeatRuleSpec>) -> String {
    let Some(spec) = rule.filter(|r| r.mode != RepeatModeUi::None) else {
        return "不重复".to_string();
    };
    let interval = spec
        .interval
        .clamp(REPEAT_INTERVAL_MIN, REPEAT_INTERVAL_MAX);
    let base = format!("每 {interval} {}", spec.unit.sentence_unit());

    let detail = match spec.unit {
        RepeatUnitUi::Weeks if !spec.weekdays.is_empty() => {
            let names: Vec<&str> = spec
                .weekdays
                .to_vec()
                .into_iter()
                .map(weekday_full_label)
                .collect();
            format!("（{}）", names.join("、"))
        }
        RepeatUnitUi::Months if spec.month_end => "（月末最后一天）".to_string(),
        _ => String::new(),
    };

    let mut out = match spec.mode {
        RepeatModeUi::None => return "不重复".to_string(),
        RepeatModeUi::FixedSchedule => format!("{base}{detail} · 按计划排期"),
        RepeatModeUi::AfterCompletion => format!("完成后{base}{detail}"),
    };
    if spec.mode == RepeatModeUi::FixedSchedule && !spec.catch_up_automatically {
        out.push_str(" · 逐期补完");
    }
    if let Some(cond) = spec.end_condition {
        match cond {
            RepeatEndCondition::RemainingOccurrences(n) => {
                out.push_str(&format!(" · 剩余 {n} 次"));
            }
            RepeatEndCondition::UntilDate(date) => {
                out.push_str(&format!(" · 截至 {}", date.format("%Y-%m-%d")));
            }
        }
    }
    out
}

/// Formats a compact Simplified Chinese label suitable for main-stage task row repeat chips.
pub fn format_repeat_chip_label(spec: &RepeatRuleSpec) -> String {
    if spec.mode == RepeatModeUi::None {
        return String::new();
    }
    let interval = spec
        .interval
        .clamp(REPEAT_INTERVAL_MIN, REPEAT_INTERVAL_MAX);
    match spec.mode {
        RepeatModeUi::None => String::new(),
        RepeatModeUi::FixedSchedule => match spec.unit {
            RepeatUnitUi::Days => {
                if interval == 1 {
                    "每天".to_string()
                } else {
                    format!("每 {interval} 天")
                }
            }
            RepeatUnitUi::Weeks => {
                let days = spec.weekdays.to_vec();
                if interval == 1 {
                    if days.is_empty() {
                        "每周".to_string()
                    } else if days.len() <= 2 {
                        let chars: Vec<&str> = days.into_iter().map(weekday_char_label).collect();
                        format!("每周{}", chars.join("、"))
                    } else {
                        format!("每周 {} 天", days.len())
                    }
                } else {
                    format!("每 {interval} 周")
                }
            }
            RepeatUnitUi::Months => {
                if spec.month_end {
                    if interval == 1 {
                        "每月末".to_string()
                    } else {
                        format!("每 {interval} 月末")
                    }
                } else if interval == 1 {
                    "每月".to_string()
                } else {
                    format!("每 {interval} 个月")
                }
            }
            RepeatUnitUi::Years => {
                if interval == 1 {
                    "每年".to_string()
                } else {
                    format!("每 {interval} 年")
                }
            }
        },
        RepeatModeUi::AfterCompletion => match spec.unit {
            RepeatUnitUi::Days => format!("完成后 {interval} 天"),
            RepeatUnitUi::Weeks => format!("完成后 {interval} 周"),
            RepeatUnitUi::Months => {
                if spec.month_end {
                    format!("完成后 {interval} 月末")
                } else {
                    format!("完成后 {interval} 月")
                }
            }
            RepeatUnitUi::Years => format!("完成后 {interval} 年"),
        },
    }
}

/// Renders a compact repeat badge (`↻ 每周一、四` / `↻ 完成后 3 天`) for main-stage task rows
/// and selected blue task cards.
///
/// Returns `true` if clicked (so callers can select the task or jump to the repeat inspector card).
pub fn render_repeat_chip(ui: &mut Ui<'_>, spec: &RepeatRuleSpec, selected: bool) -> bool {
    let palette = Palette::from_theme(&ui.theme());
    render_repeat_chip_with_palette(ui, &palette, spec, selected)
}

/// Crate-internal helper reusing an already-resolved [`Palette`].
pub(crate) fn render_repeat_chip_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    spec: &RepeatRuleSpec,
    selected: bool,
) -> bool {
    if spec.mode == RepeatModeUi::None {
        return false;
    }

    let chip_label = format_repeat_chip_label(spec);
    let full_summary = format_repeat_summary(Some(spec));
    let accent = if palette.is_dark {
        Color::hex(0x8B95F6)
    } else {
        COLOR_INBOX
    };
    let bg = if selected {
        accent.alpha(if palette.is_dark { 0.24 } else { 0.16 })
    } else {
        accent.alpha(if palette.is_dark { 0.15 } else { 0.10 })
    };
    let border = accent.alpha(if palette.is_dark { 0.45 } else { 0.34 });

    let (icon_clicked, row_resp) = ui
        .row()
        .px(6)
        .py(1)
        .gap(4)
        .items_center()
        .bg(bg)
        .border(1, border)
        .rounded(999)
        .children_with_response(|ui| {
            let icon_clicked = ui
                .canvas(12, 12)
                .paint(|p| {
                    p.icon(IconName::Repeat, Rect::new(0.0, 0.0, 12.0, 12.0), accent);
                })
                .clicked();
            ui.text(&chip_label)
                .text_size(11)
                .font_medium()
                .text_color(accent);
            icon_clicked
        });

    if row_resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&row_resp, format!("重复规则：{full_summary}"));
    icon_clicked || row_resp.clicked()
}

/// Renders the complete OmniFocus 4-styled white rounded Repeat inspector card (`F-42` & `F-43`).
///
/// Updates `state` in place for responsive immediate-mode feedback and returns any deferred
/// [`RepeatUiAction`]s to persist into `fovea-core`.
pub fn render_repeat_inspector_card(
    ui: &mut Ui<'_>,
    state: &mut RepeatDraftState,
) -> Vec<RepeatUiAction> {
    let palette = Palette::from_theme(&ui.theme());
    render_repeat_inspector_card_with_palette(ui, &palette, state)
}

/// Crate-internal helper reusing an already-resolved [`Palette`].
pub(crate) fn render_repeat_inspector_card_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut RepeatDraftState,
) -> Vec<RepeatUiAction> {
    let mut actions = Vec::new();
    let accent = if palette.is_dark {
        Color::hex(0x8B95F6)
    } else {
        COLOR_INBOX
    };

    ui.column()
        .w_fill()
        .p(8)
        .gap(6)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            // ---------------------------------------------------------------
            // 1. Header row: `重复` + right micro-status
            // ---------------------------------------------------------------
            let header_status = match state.current_rule() {
                Some(spec) => format_repeat_chip_label(&spec),
                None => "不重复".to_string(),
            };
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .gap(6)
                .children(|ui| {
                    ui.row().gap(5).items_center().children(|ui| {
                        ui.icon(IconName::Repeat).size(13).text_color(
                            if state.mode == RepeatModeUi::None {
                                palette.text_muted
                            } else {
                                accent
                            },
                        );
                        ui.text("重复")
                            .text_size(13)
                            .font_semibold()
                            .text_color(palette.text_primary);
                    });
                    ui.text(&header_status)
                        .text_size(11)
                        .font_medium()
                        .text_color(if state.mode == RepeatModeUi::None {
                            palette.text_muted
                        } else {
                            accent
                        })
                        .truncate();
                });

            // ---------------------------------------------------------------
            // 2. 3-segment mode capsule: `无 | 固定周期 | 完成后`
            // ---------------------------------------------------------------
            if let Some(next_mode) = repeat_mode_segmented_control(ui, palette, state.mode)
                && next_mode != state.mode
            {
                let prev_mode = state.mode;
                state.mode = next_mode;
                if next_mode == RepeatModeUi::None {
                    state.month_end = false;
                    state.anchor_day = None;
                    state.has_persisted_rule = false;
                    if prev_mode != RepeatModeUi::None {
                        actions.push(RepeatUiAction::ClearRule);
                    }
                } else {
                    state.interval = state
                        .interval
                        .clamp(REPEAT_INTERVAL_MIN, REPEAT_INTERVAL_MAX);
                    state.interval_text = state.interval.to_string();
                    if state.unit == RepeatUnitUi::Weeks
                        && state.weekdays.is_empty()
                        && let Some(anchor) = state.anchor_weekday
                    {
                        state.weekdays.insert(anchor);
                    }
                    if let Some(spec) = state.current_rule() {
                        actions.push(RepeatUiAction::ChangeRule(spec));
                    }
                }
            }

            if state.mode == RepeatModeUi::None {
                state.clear_focus_flags();
                return;
            }

            // ---------------------------------------------------------------
            // 3. Interval row: `每` + [-] + integer input + [+] + unit pills
            // ---------------------------------------------------------------
            ui.column().w_fill().gap(6).children(|ui| {
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    ui.text("每")
                        .text_size(12)
                        .font_medium()
                        .text_color(palette.text_secondary);

                    if stepper_mini_button(
                        ui,
                        palette,
                        IconName::Minus,
                        "减少重复间隔",
                        "减少间隔数值",
                        state.interval <= REPEAT_INTERVAL_MIN,
                    ) {
                        state.interval = (state.interval - 1).max(REPEAT_INTERVAL_MIN);
                        state.interval_text = state.interval.to_string();
                        if let Some(spec) = state.current_rule() {
                            actions.push(RepeatUiAction::ChangeRule(spec));
                        }
                    }

                    let resp = ui
                        .text_input(&mut state.interval_text)
                        .small()
                        .w(52)
                        .placeholder("1")
                        .aria_label("重复间隔数值")
                        .response();
                    let blurred = state.interval_was_focused && !resp.focused();
                    state.interval_was_focused = resp.focused();

                    if resp.submitted() || blurred {
                        match parse_repeat_interval_input(&state.interval_text) {
                            Ok(parsed) => {
                                state.interval_text = parsed.to_string();
                                if parsed != state.interval {
                                    state.interval = parsed;
                                    if let Some(spec) = state.current_rule() {
                                        actions.push(RepeatUiAction::ChangeRule(spec));
                                    }
                                }
                            }
                            Err(msg) => {
                                state.interval_text = state.interval.to_string();
                                actions.push(RepeatUiAction::ReportValidationError(msg));
                            }
                        }
                    }

                    if stepper_mini_button(
                        ui,
                        palette,
                        IconName::Plus,
                        "增加重复间隔",
                        "增加间隔数值",
                        state.interval >= REPEAT_INTERVAL_MAX,
                    ) {
                        state.interval = (state.interval + 1).min(REPEAT_INTERVAL_MAX);
                        state.interval_text = state.interval.to_string();
                        if let Some(spec) = state.current_rule() {
                            actions.push(RepeatUiAction::ChangeRule(spec));
                        }
                    }

                    if let Some(next_unit) = repeat_unit_segmented_control(ui, palette, state.unit)
                        && next_unit != state.unit
                    {
                        state.unit = next_unit;
                        match next_unit {
                            RepeatUnitUi::Days | RepeatUnitUi::Weeks => {
                                state.month_end = false;
                                state.anchor_day = None;
                            }
                            RepeatUnitUi::Years => {
                                state.month_end = false;
                            }
                            RepeatUnitUi::Months => {
                                state.month_end = state.anchor_day == Some(31);
                            }
                        }
                        if next_unit == RepeatUnitUi::Weeks
                            && state.weekdays.is_empty()
                            && let Some(anchor) = state.anchor_weekday
                        {
                            state.weekdays.insert(anchor);
                        }
                        if let Some(spec) = state.current_rule() {
                            actions.push(RepeatUiAction::ChangeRule(spec));
                        }
                    }
                });

                // -----------------------------------------------------------
                // 4. Weekly weekday multi-select buttons (`一 二 三 四 五 六 日`)
                // -----------------------------------------------------------
                if state.unit == RepeatUnitUi::Weeks {
                    ui.column().w_fill().gap(4).children(|ui| {
                        ui.row()
                            .w_fill()
                            .justify_between()
                            .items_center()
                            .children(|ui| {
                                ui.text("重复星期")
                                    .text_size(11)
                                    .font_medium()
                                    .text_color(palette.text_secondary);
                                let hint = if state.weekdays.is_empty() {
                                    if let Some(anchor) = state.anchor_weekday {
                                        format!("默认按排期（{}）", weekday_full_label(anchor))
                                    } else {
                                        "未选时按当前排期星期".to_string()
                                    }
                                } else {
                                    format!("已选 {} 天", state.weekdays.count())
                                };
                                ui.text(&hint).text_size(11).text_color(palette.text_muted);
                            });

                        ui.row().w_fill().gap(4).items_center().children(|ui| {
                            for day in ALL_WEEKDAYS {
                                let selected = state.weekdays.contains(day);
                                if weekday_toggle_button(ui, palette, accent, day, selected)
                                    && state.weekdays.toggle_keeping_at_least_one(day)
                                    && let Some(spec) = state.current_rule()
                                {
                                    actions.push(RepeatUiAction::ChangeRule(spec));
                                }
                            }
                        });
                    });
                }

                // -----------------------------------------------------------
                // 5. Monthly "pin last day of month" toggle capsule
                // -----------------------------------------------------------
                if state.unit == RepeatUnitUi::Months
                    && month_end_toggle_row(ui, palette, accent, state.month_end)
                {
                    state.month_end = !state.month_end;
                    if state.month_end {
                        state.anchor_day = Some(31);
                    } else if state.anchor_day == Some(31) {
                        state.anchor_day = None;
                    }
                    if let Some(spec) = state.current_rule() {
                        actions.push(RepeatUiAction::ChangeRule(spec));
                    }
                }

                // -----------------------------------------------------------
                // 5B. Overdue auto-catch-up toggle (`FixedSchedule`, `OPT-22`)
                // -----------------------------------------------------------
                if state.mode == RepeatModeUi::FixedSchedule
                    && catch_up_toggle_row(ui, palette, accent, state.catch_up_automatically)
                {
                    state.catch_up_automatically = !state.catch_up_automatically;
                    if let Some(spec) = state.current_rule() {
                        actions.push(RepeatUiAction::ChangeRule(spec));
                    }
                }

                // -----------------------------------------------------------
                // 5C. End condition (`永不 | 次数 | 截止日`, `OPT-22`)
                // -----------------------------------------------------------
                render_repeat_end_condition_controls(ui, palette, state, &mut actions);
            });

            // ---------------------------------------------------------------
            // 6. Human-readable Chinese preview & quick actions
            // ---------------------------------------------------------------
            let summary = format_repeat_summary(state.current_rule().as_ref());
            ui.row()
                .w_fill()
                .px(8)
                .py(6)
                .gap(6)
                .items_center()
                .bg(palette.inspector_pill_bg)
                .border(1, palette.inspector_border)
                .rounded(6)
                .children(|ui| {
                    ui.icon(IconName::Repeat).size(12).text_color(accent);
                    ui.text(&summary)
                        .text_size(11)
                        .font_medium()
                        .text_color(palette.text_secondary);
                });

            if state.has_persisted_rule {
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    if card_action_button(
                        ui,
                        palette,
                        IconName::SkipForward,
                        "跳过本次",
                        "跳过本次重复",
                        "跳过本次排期并推进至下一次重复（不标记为已完成）",
                        false,
                    ) {
                        actions.push(RepeatUiAction::SkipCurrentOccurrence);
                    }

                    if card_action_button(
                        ui,
                        palette,
                        IconName::Close,
                        "清除重复",
                        "清除重复规则",
                        "移除此任务的重复规则",
                        true,
                    ) {
                        state.mode = RepeatModeUi::None;
                        state.month_end = false;
                        state.anchor_day = None;
                        state.has_persisted_rule = false;
                        actions.push(RepeatUiAction::ClearRule);
                    }
                });
            }
        });

    actions
}

// ---------------------------------------------------------------------------
// Internal UI Sub-widgets (matching `inspector.rs` geometry & `Palette` tokens)
// ---------------------------------------------------------------------------

fn repeat_mode_segmented_control(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: RepeatModeUi,
) -> Option<RepeatModeUi> {
    const MODES: [(RepeatModeUi, &str, &str); 3] = [
        (RepeatModeUi::None, "重复模式：无", "不重复此任务"),
        (
            RepeatModeUi::FixedSchedule,
            "重复模式：固定周期",
            "按固定排期周期推进，不受实际完成时间影响",
        ),
        (
            RepeatModeUi::AfterCompletion,
            "重复模式：完成后",
            "自实际完成日期起顺延指定周期后再次出现",
        ),
    ];

    let mut chosen = None;
    ui.row()
        .w_fill()
        .h(28)
        .p(2)
        .bg(palette.inspector_field_bg)
        .rounded(7)
        .items_center()
        .children(|ui| {
            for (idx, &(mode, aria, tip)) in MODES.iter().enumerate() {
                if idx > 0 {
                    let prev_active = MODES[idx - 1].0 == current;
                    let this_active = mode == current;
                    let div_color = if prev_active || this_active {
                        COLOR_TRANSPARENT
                    } else {
                        palette.inspector_seg_divider
                    };
                    ui.container(Style::default().w(1).h(14).bg(div_color));
                }
                if segment_text_button(
                    ui,
                    palette,
                    mode.short_label(),
                    aria,
                    tip,
                    mode == current,
                    false,
                    72.0,
                    24.0,
                ) {
                    chosen = Some(mode);
                }
            }
        });
    chosen
}

fn repeat_unit_segmented_control(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: RepeatUnitUi,
) -> Option<RepeatUnitUi> {
    let mut chosen = None;
    ui.row()
        .w_fill()
        .h(26)
        .p(1)
        .bg(palette.inspector_field_bg)
        .rounded(6)
        .items_center()
        .children(|ui| {
            for (idx, &unit) in RepeatUnitUi::ALL.iter().enumerate() {
                if idx > 0 {
                    let prev_active = RepeatUnitUi::ALL[idx - 1] == current;
                    let this_active = unit == current;
                    let div_color = if prev_active || this_active {
                        COLOR_TRANSPARENT
                    } else {
                        palette.inspector_seg_divider
                    };
                    ui.container(Style::default().w(1).h(12).bg(div_color));
                }
                let aria = format!("重复单位：{}", unit.short_label());
                let tip = format!("按{}重复", unit.short_label());
                if segment_text_button(
                    ui,
                    palette,
                    unit.short_label(),
                    &aria,
                    &tip,
                    unit == current,
                    false,
                    30.0,
                    24.0,
                ) {
                    chosen = Some(unit);
                }
            }
        });
    chosen
}

fn stepper_mini_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    icon: IconName,
    aria_label: &str,
    tooltip: &str,
    disabled: bool,
) -> bool {
    const SIZE: f32 = 24.0;
    let resp = focusable_button_canvas(ui, SIZE, SIZE, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if disabled { "禁用" } else { "可用" })
        .rounded(5)
        .paint(|p| {
            let hovered = !disabled && p.response().hovered();
            let pressed = !disabled && p.response().pressed();
            let bg = if pressed {
                palette.inspector_seg_pressed_bg
            } else if hovered {
                palette.inspector_seg_hover_bg
            } else {
                palette.inspector_field_bg
            };
            p.rounded(Rect::new(0.0, 0.0, SIZE, SIZE), 5.0, bg);
            let fg = if disabled {
                palette.toolbar_icon_muted
            } else {
                palette.text_primary
            };
            p.icon(icon, Rect::new(6.0, 6.0, 12.0, 12.0), fg);
        });
    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, disabled)
}

fn weekday_toggle_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    day: Weekday,
    selected: bool,
) -> bool {
    const HEIGHT: f32 = 26.0;
    let label = weekday_char_label(day);
    let aria = format!("重复星期：{}", weekday_full_label(day));
    let tip = format!(
        "{}（点击{}）",
        weekday_full_label(day),
        if selected { "取消选中" } else { "选中" }
    );

    let resp = focusable_button_canvas(ui, Sizing::FILL, HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(&aria)
        .aria_value(if selected { "已选中" } else { "未选中" })
        .rounded(6)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { 28.0 };
            let h = if raw_h > 1.0 { raw_h } else { HEIGHT };
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            let bg = if selected {
                if pressed {
                    accent.mix(Color::hex(0x000000), 0.14)
                } else if hovered {
                    accent.mix(COLOR_WHITE, 0.12)
                } else {
                    accent
                }
            } else if pressed {
                palette.inspector_seg_pressed_bg
            } else if hovered {
                palette.inspector_seg_hover_bg
            } else {
                palette.inspector_field_bg
            };
            p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, bg);

            let fg = if selected {
                COLOR_WHITE
            } else {
                palette.text_primary
            };
            let font = if selected {
                Font::ui(11.0).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(11.0).weight(FontWeight::MEDIUM)
            };
            let tw = p.measure(font, label);
            let tx = ((w - tw) / 2.0).max(2.0);
            let ty = ((h - 13.0) / 2.0).max(2.0);
            p.text(font, (tx, ty), label, fg);
        });
    if resp.rect().w <= 0.0 {
        ui.request_repaint();
    }
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, &tip);
    canvas_activated(ui, &resp, false)
}

fn month_end_toggle_row(ui: &mut Ui<'_>, palette: &Palette, accent: Color, active: bool) -> bool {
    const HEIGHT: f32 = 34.0;
    let resp = focusable_button_canvas(ui, Sizing::FILL, HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Switch)
        .aria_label("月末对齐（每月最后一天）")
        .aria_value(if active { "已开启" } else { "已关闭" })
        .rounded(6)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { 240.0 };
            let h = if raw_h > 1.0 { raw_h } else { HEIGHT };
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();

            let bg = if active {
                if pressed {
                    accent.alpha(0.20)
                } else if hovered {
                    accent.alpha(0.15)
                } else {
                    accent.alpha(0.10)
                }
            } else if pressed {
                palette.inspector_seg_pressed_bg
            } else if hovered {
                palette.inspector_seg_hover_bg
            } else {
                palette.inspector_pill_bg
            };
            p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, bg);

            // Title + subtle description on the left
            let title_font = Font::ui(11.5).weight(FontWeight::MEDIUM);
            p.text(
                title_font,
                (8.0, 4.0),
                "月末对齐（每月最后一天）",
                palette.text_primary,
            );
            let sub_font = Font::ui(10.0);
            p.text(
                sub_font,
                (8.0, 18.5),
                "防止小月或二月因 31 日产生日期漂移",
                palette.text_muted,
            );

            // Compact capsule switch on the right
            let track_w = 30.0;
            let track_h = 16.0;
            let track_x = (w - track_w - 8.0).max(160.0);
            let track_y = (h - track_h) / 2.0;
            let track_color = if active {
                accent
            } else {
                palette.inspector_seg_divider
            };
            p.rounded(
                Rect::new(track_x, track_y, track_w, track_h),
                track_h / 2.0,
                track_color,
            );
            let knob_size = 12.0;
            let knob_x = if active {
                track_x + track_w - knob_size - 2.0
            } else {
                track_x + 2.0
            };
            p.rounded(
                Rect::new(knob_x, track_y + 2.0, knob_size, knob_size),
                knob_size / 2.0,
                COLOR_WHITE,
            );
        });
    if resp.rect().w <= 0.0 {
        ui.request_repaint();
    }
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, "开启后按月重复将始终落在每个月的最后一天");
    canvas_activated(ui, &resp, false)
}

fn catch_up_toggle_row(ui: &mut Ui<'_>, palette: &Palette, accent: Color, active: bool) -> bool {
    const HEIGHT: f32 = 28.0;
    let resp = focusable_button_canvas(ui, Sizing::FILL, HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Switch)
        .aria_label("重复逾期自动追赶")
        .aria_value(if active { "已开启" } else { "已关闭" })
        .rounded(6)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { 240.0 };
            let h = if raw_h > 1.0 { raw_h } else { HEIGHT };
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();

            let bg = if active {
                if pressed {
                    accent.alpha(0.18)
                } else if hovered {
                    accent.alpha(0.13)
                } else {
                    accent.alpha(0.08)
                }
            } else if pressed {
                palette.inspector_seg_pressed_bg
            } else if hovered {
                palette.inspector_seg_hover_bg
            } else {
                palette.inspector_pill_bg
            };
            p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, bg);

            let title_font = Font::ui(11.0).weight(FontWeight::MEDIUM);
            let title = if active {
                "逾期自动追赶（跳过漏期）"
            } else {
                "逾期逐期补完（不跳期）"
            };
            p.text(
                title_font,
                (8.0, (h - 13.0) / 2.0),
                title,
                palette.text_primary,
            );

            let track_w = 28.0;
            let track_h = 15.0;
            let track_x = (w - track_w - 8.0).max(160.0);
            let track_y = (h - track_h) / 2.0;
            let track_color = if active {
                accent
            } else {
                palette.inspector_seg_divider
            };
            p.rounded(
                Rect::new(track_x, track_y, track_w, track_h),
                track_h / 2.0,
                track_color,
            );
            let knob_size = 11.0;
            let knob_x = if active {
                track_x + track_w - knob_size - 2.0
            } else {
                track_x + 2.0
            };
            p.rounded(
                Rect::new(knob_x, track_y + 2.0, knob_size, knob_size),
                knob_size / 2.0,
                COLOR_WHITE,
            );
        });
    if resp.rect().w <= 0.0 {
        ui.request_repaint();
    }
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(
        &resp,
        "开启后逾期多期时直接跳到下一个未来周期；关闭后每次完成仅推进 1 个周期",
    );
    canvas_activated(ui, &resp, false)
}

fn parse_repeat_end_date_input(raw: &str) -> Result<NaiveDate, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("重复截止日期不能为空，请输入如 2026-12-31 或 +30d。".to_string());
    }
    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        return Ok(date);
    }
    let now_local = chrono::Local::now().naive_local();
    parse_smart_datetime(trimmed, now_local, DefaultClockPolicy::DueEndOfDay)
        .map(|dt| dt.date())
        .map_err(|_| "无法识别重复截止日期，支持格式如 2026-12-31、+30d 或 月底。".to_string())
}

fn render_repeat_end_condition_controls(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut RepeatDraftState,
    actions: &mut Vec<RepeatUiAction>,
) {
    ui.column().w_fill().gap(4).children(|ui| {
        ui.row().w_fill().gap(6).items_center().children(|ui| {
            ui.text("结束")
                .text_size(11.5)
                .font_medium()
                .text_color(palette.text_secondary);

            ui.row()
                .w_fill()
                .h(24)
                .p(1)
                .bg(palette.inspector_field_bg)
                .rounded(6)
                .items_center()
                .children(|ui| {
                    for (idx, &end_mode) in RepeatEndModeUi::ALL.iter().enumerate() {
                        if idx > 0 {
                            let prev_active = RepeatEndModeUi::ALL[idx - 1] == state.end_mode;
                            let this_active = end_mode == state.end_mode;
                            let div_color = if prev_active || this_active {
                                COLOR_TRANSPARENT
                            } else {
                                palette.inspector_seg_divider
                            };
                            ui.container(Style::default().w(1).h(12).bg(div_color));
                        }
                        let aria = format!("重复结束条件：{}", end_mode.short_label());
                        let tip = match end_mode {
                            RepeatEndModeUi::Never => "无限重复，不设结束条件",
                            RepeatEndModeUi::AfterCount => "按剩余次数自动停止重复",
                            RepeatEndModeUi::UntilDate => "到达指定日期后自动停止重复",
                        };
                        if segment_text_button(
                            ui,
                            palette,
                            end_mode.short_label(),
                            &aria,
                            tip,
                            end_mode == state.end_mode,
                            false,
                            56.0,
                            22.0,
                        ) && end_mode != state.end_mode
                        {
                            state.end_mode = end_mode;
                            match end_mode {
                                RepeatEndModeUi::Never => {
                                    state.end_count_was_focused = false;
                                    state.end_date_was_focused = false;
                                }
                                RepeatEndModeUi::AfterCount => {
                                    state.end_count = state
                                        .end_count
                                        .clamp(REPEAT_INTERVAL_MIN, REPEAT_INTERVAL_MAX);
                                    state.end_count_text = state.end_count.to_string();
                                }
                                RepeatEndModeUi::UntilDate => {
                                    if state.end_date.is_none() {
                                        let default_date = chrono::Local::now().date_naive()
                                            + chrono::TimeDelta::days(30);
                                        state.end_date = Some(default_date);
                                        state.end_date_text =
                                            default_date.format("%Y-%m-%d").to_string();
                                    }
                                }
                            }
                            if let Some(spec) = state.current_rule() {
                                actions.push(RepeatUiAction::ChangeRule(spec));
                            }
                        }
                    }
                });
        });

        match state.end_mode {
            RepeatEndModeUi::Never => {
                state.end_count_was_focused = false;
                state.end_date_was_focused = false;
            }
            RepeatEndModeUi::AfterCount => {
                state.end_date_was_focused = false;
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    ui.text("剩余")
                        .text_size(11.5)
                        .text_color(palette.text_secondary);

                    if stepper_mini_button(
                        ui,
                        palette,
                        IconName::Minus,
                        "减少重复剩余次数",
                        "减少 1 次",
                        state.end_count <= REPEAT_INTERVAL_MIN,
                    ) {
                        state.end_count =
                            state.end_count.saturating_sub(1).max(REPEAT_INTERVAL_MIN);
                        state.end_count_text = state.end_count.to_string();
                        if let Some(spec) = state.current_rule() {
                            actions.push(RepeatUiAction::ChangeRule(spec));
                        }
                    }

                    let resp = ui
                        .text_input(&mut state.end_count_text)
                        .small()
                        .w(52)
                        .placeholder("5")
                        .aria_label("重复剩余次数")
                        .response();
                    let blurred = state.end_count_was_focused && !resp.focused();
                    state.end_count_was_focused = resp.focused();
                    if resp.submitted() || blurred {
                        match parse_repeat_interval_input(&state.end_count_text) {
                            Ok(parsed) => {
                                state.end_count_text = parsed.to_string();
                                if parsed != state.end_count {
                                    state.end_count = parsed;
                                    if let Some(spec) = state.current_rule() {
                                        actions.push(RepeatUiAction::ChangeRule(spec));
                                    }
                                }
                            }
                            Err(_) => {
                                state.end_count_text = state.end_count.to_string();
                                actions.push(RepeatUiAction::ReportValidationError(
                                    "重复剩余次数需为 1 至 999 的正整数。".to_string(),
                                ));
                            }
                        }
                    }

                    if stepper_mini_button(
                        ui,
                        palette,
                        IconName::Plus,
                        "增加重复剩余次数",
                        "增加 1 次",
                        state.end_count >= REPEAT_INTERVAL_MAX,
                    ) {
                        state.end_count =
                            state.end_count.saturating_add(1).min(REPEAT_INTERVAL_MAX);
                        state.end_count_text = state.end_count.to_string();
                        if let Some(spec) = state.current_rule() {
                            actions.push(RepeatUiAction::ChangeRule(spec));
                        }
                    }

                    ui.text("次后结束")
                        .text_size(11)
                        .text_color(palette.text_muted);
                });
            }
            RepeatEndModeUi::UntilDate => {
                state.end_count_was_focused = false;
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    ui.text("截至")
                        .text_size(11.5)
                        .text_color(palette.text_secondary);

                    let resp = ui
                        .text_input(&mut state.end_date_text)
                        .small()
                        .w_fill()
                        .placeholder("YYYY-MM-DD")
                        .aria_label("重复截止日期")
                        .response();
                    let blurred = state.end_date_was_focused && !resp.focused();
                    state.end_date_was_focused = resp.focused();
                    if resp.submitted() || blurred {
                        match parse_repeat_end_date_input(&state.end_date_text) {
                            Ok(parsed) => {
                                state.end_date_text = parsed.format("%Y-%m-%d").to_string();
                                if state.end_date != Some(parsed) {
                                    state.end_date = Some(parsed);
                                    if let Some(spec) = state.current_rule() {
                                        actions.push(RepeatUiAction::ChangeRule(spec));
                                    }
                                }
                            }
                            Err(msg) => {
                                state.end_date_text = state
                                    .end_date
                                    .map(|d| d.format("%Y-%m-%d").to_string())
                                    .unwrap_or_default();
                                actions.push(RepeatUiAction::ReportValidationError(msg));
                            }
                        }
                    }

                    let cal_btn = ui
                        .button("选择重复截止日期")
                        .icon(IconName::Calendar)
                        .icon_only()
                        .outline()
                        .small()
                        .aria_label("选择重复截止日期")
                        .tooltip("打开日历选择重复结束日期")
                        .response();

                    ui.popover(&cal_btn).align(Align::End).children(|ui| {
                        let mut picked = state
                            .end_date
                            .and_then(|d| Date::new(d.year(), d.month() as u8, d.day() as u8));
                        if ui.calendar(&mut picked).changed()
                            && let Some(cdate) = picked
                            && let Some(nd) = NaiveDate::from_ymd_opt(
                                cdate.year(),
                                u32::from(cdate.month()),
                                u32::from(cdate.day()),
                            )
                        {
                            state.end_date = Some(nd);
                            state.end_date_text = nd.format("%Y-%m-%d").to_string();
                            if let Some(spec) = state.current_rule() {
                                actions.push(RepeatUiAction::ChangeRule(spec));
                            }
                            ui.close_popover();
                        }
                    });
                });
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Inline Selected-Row Estimate & Repeat Popovers (`OPT-29` detail #4 for Wave 4C)
// ---------------------------------------------------------------------------

/// Deferred action emitted by [`render_inline_estimate_popover`] when editing a task's estimated
/// duration directly from a selected task card chip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineEstimatePopoverAction {
    /// Update (`Some(minutes)`) or clear (`None`) the task's estimated duration.
    SetMinutes(Option<u32>),
    /// Validation error for malformed custom duration input.
    ReportValidationError(String),
}

/// Combined action emitted by [`render_inline_repeat_and_estimate_popover`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineRepeatOrEstimateAction {
    Estimate(InlineEstimatePopoverAction),
    Repeat(RepeatUiAction),
}

/// Quick duration presets (`5m / 15m / 30m / 60m`) shared by inline estimate popovers.
pub const INLINE_DURATION_PRESETS: [u32; 4] = [5, 15, 30, 60];

/// Renders a compact anchored popover for editing a task's estimated duration directly from a
/// selected task row chip (`OPT-29`).
pub fn render_inline_estimate_popover(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current_minutes: Option<u32>,
    draft_text: &mut String,
    was_focused: &mut bool,
) -> Vec<InlineEstimatePopoverAction> {
    let mut actions = Vec::new();
    let accent = palette.toolbar_active_fg;

    ui.column().w_fill().gap(6).children(|ui| {
        ui.row()
            .w_fill()
            .justify_between()
            .items_center()
            .children(|ui| {
                ui.text("预计时长")
                    .text_size(12)
                    .font_semibold()
                    .text_color(palette.text_primary);
                let label = current_minutes
                    .map(format_duration_long)
                    .unwrap_or_else(|| "未设置".to_string());
                ui.text(&label).text_size(11).font_medium().text_color(
                    if current_minutes.is_some() {
                        accent
                    } else {
                        palette.text_muted
                    },
                );
            });

        // Quick preset bar: 5m | 15m | 30m | 60m | 清除
        ui.row()
            .w_fill()
            .h(26)
            .p(1)
            .bg(palette.inspector_field_bg)
            .rounded(6)
            .items_center()
            .children(|ui| {
                for (idx, &mins) in INLINE_DURATION_PRESETS.iter().enumerate() {
                    if idx > 0 {
                        ui.container(
                            Style::default()
                                .w(1)
                                .h(12)
                                .bg(palette.inspector_seg_divider),
                        );
                    }
                    let label = format!("{mins}m");
                    let aria = format!("行内预计时长：{mins} 分钟");
                    let tip = format!("将预计时长设为 {mins} 分钟");
                    let active = current_minutes == Some(mins);
                    if segment_text_button(
                        ui, palette, &label, &aria, &tip, active, false, 36.0, 24.0,
                    ) {
                        *draft_text = mins.to_string();
                        actions.push(InlineEstimatePopoverAction::SetMinutes(Some(mins)));
                    }
                }
                ui.container(
                    Style::default()
                        .w(1)
                        .h(12)
                        .bg(palette.inspector_seg_divider),
                );
                if segment_text_button(
                    ui,
                    palette,
                    "✕",
                    "行内清除预计时长",
                    "清除预计时长",
                    false,
                    current_minutes.is_none(),
                    28.0,
                    24.0,
                ) {
                    draft_text.clear();
                    actions.push(InlineEstimatePopoverAction::SetMinutes(None));
                }
            });

        // Custom minutes input + apply
        ui.row().w_fill().gap(6).items_center().children(|ui| {
            let resp = ui
                .text_input(draft_text)
                .small()
                .w_fill()
                .placeholder("自定义分钟数，如 45")
                .aria_label("行内自定义预计时长")
                .response();
            let blurred = *was_focused && !resp.focused();
            *was_focused = resp.focused();
            if resp.submitted() || blurred {
                let trimmed = draft_text.trim();
                if trimmed.is_empty() {
                    if current_minutes.is_some() {
                        actions.push(InlineEstimatePopoverAction::SetMinutes(None));
                    }
                } else {
                    match trimmed.parse::<u32>() {
                        Ok(val) if (1..=99_999).contains(&val) => {
                            *draft_text = val.to_string();
                            if current_minutes != Some(val) {
                                actions.push(InlineEstimatePopoverAction::SetMinutes(Some(val)));
                            }
                        }
                        _ => {
                            *draft_text =
                                current_minutes.map(|m| m.to_string()).unwrap_or_default();
                            actions.push(InlineEstimatePopoverAction::ReportValidationError(
                                "预计时长需为 1 至 99999 的正整数分钟。".to_string(),
                            ));
                        }
                    }
                }
            }
            ui.text("分钟").text_size(11).text_color(palette.text_muted);
        });
    });

    actions
}

/// Renders a compact anchored popover for editing a task's repeat rule directly from a selected
/// task row chip (`OPT-29`).
pub fn render_inline_repeat_popover(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut RepeatDraftState,
) -> Vec<RepeatUiAction> {
    render_repeat_inspector_card_with_palette(ui, palette, state)
}

/// Renders a combined lightweight anchored popover for editing both estimated duration and repeat
/// rules in place when clicking Row 2 chips on a selected task card (`OPT-29` for Wave 4C).
pub fn render_inline_repeat_and_estimate_popover(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current_minutes: Option<u32>,
    estimate_draft: &mut String,
    estimate_was_focused: &mut bool,
    repeat_state: &mut RepeatDraftState,
) -> Vec<InlineRepeatOrEstimateAction> {
    let mut actions = Vec::new();
    ui.column().w_fill().gap(8).children(|ui| {
        for act in render_inline_estimate_popover(
            ui,
            palette,
            current_minutes,
            estimate_draft,
            estimate_was_focused,
        ) {
            actions.push(InlineRepeatOrEstimateAction::Estimate(act));
        }
        ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));
        for act in render_inline_repeat_popover(ui, palette, repeat_state) {
            actions.push(InlineRepeatOrEstimateAction::Repeat(act));
        }
    });
    actions
}

fn card_action_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    icon: IconName,
    label: &str,
    aria_label: &str,
    tooltip: &str,
    danger: bool,
) -> bool {
    const HEIGHT: f32 = 26.0;
    let resp = focusable_button_canvas(ui, Sizing::FILL, HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .rounded(6)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { 112.0 };
            let h = if raw_h > 1.0 { raw_h } else { HEIGHT };
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            let bg = if pressed {
                if danger {
                    palette.overdue.alpha(0.22)
                } else {
                    palette.inspector_seg_pressed_bg
                }
            } else if hovered {
                if danger {
                    palette.overdue.alpha(0.13)
                } else {
                    palette.inspector_seg_hover_bg
                }
            } else {
                palette.inspector_field_bg
            };
            p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, bg);

            let fg = if danger && (hovered || pressed) {
                palette.overdue
            } else if danger {
                palette.text_secondary
            } else {
                palette.text_primary
            };
            let font = Font::ui(11.0).weight(FontWeight::MEDIUM);
            let tw = p.measure(font, label);
            let total_w = 12.0 + 4.0 + tw;
            let start_x = ((w - total_w) / 2.0).max(4.0);
            p.icon(icon, Rect::new(start_x, (h - 12.0) / 2.0, 12.0, 12.0), fg);
            p.text(
                font,
                (start_x + 16.0, ((h - 13.0) / 2.0).max(2.0)),
                label,
                fg,
            );
        });
    if resp.rect().w <= 0.0 {
        ui.request_repaint();
    }
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, false)
}

#[allow(clippy::too_many_arguments)]
fn segment_text_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    text: &str,
    aria_label: &str,
    tooltip: &str,
    active: bool,
    disabled: bool,
    fallback_w: f32,
    height: f32,
) -> bool {
    let resp = focusable_button_canvas(ui, Sizing::FILL, height, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if active { "已选中" } else { text })
        .rounded(5)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { fallback_w };
            let h = if raw_h > 1.0 { raw_h } else { height };
            let hovered = !disabled && p.response().hovered();
            let pressed = !disabled && p.response().pressed();
            if active {
                p.rounded(
                    Rect::new(0.0, 0.0, w, h),
                    5.0,
                    palette.inspector_seg_active_bg,
                );
            } else if pressed {
                p.rounded(
                    Rect::new(0.0, 0.0, w, h),
                    5.0,
                    palette.inspector_seg_pressed_bg,
                );
            } else if hovered {
                p.rounded(
                    Rect::new(0.0, 0.0, w, h),
                    5.0,
                    palette.inspector_seg_hover_bg,
                );
            }

            let fg = if disabled {
                palette.toolbar_icon_muted
            } else if active {
                palette.inspector_seg_active_fg
            } else {
                palette.text_primary
            };
            let font = if active {
                Font::ui(11.0).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(11.0).weight(FontWeight::MEDIUM)
            };
            let tw = p.measure(font, text);
            let tx = ((w - tw) / 2.0).max(2.0);
            let ty = ((h - 13.0) / 2.0).max(2.0);
            p.text(font, (tx, ty), text, fg);
        });
    if resp.rect().w <= 0.0 {
        ui.request_repaint();
    }
    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, disabled)
}

// ---------------------------------------------------------------------------
// Minimal Zero-Dependency JSON Helpers for RepeatRuleSpec
// ---------------------------------------------------------------------------

fn split_top_level_json(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (idx, ch) in input.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '[' | '{' => depth += 1,
            ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&input[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start <= input.len() {
        parts.push(&input[start..]);
    }
    parts
}

fn split_json_kv(entry: &str) -> Option<(&str, &str)> {
    let mut in_string = false;
    let mut escaped = false;
    for (idx, ch) in entry.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            ':' => return Some((entry[..idx].trim(), entry[idx + 1..].trim())),
            _ => {}
        }
    }
    None
}

fn unquote_json_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() < 2 || !trimmed.starts_with('"') || !trimmed.ends_with('"') {
        return None;
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                other => out.push(other),
            }
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use chrono::Weekday;
    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{App, Context, Locale, Offscreen, Theme, Ui};
    use uuid::Uuid;

    use super::{
        REPEAT_INTERVAL_MAX, REPEAT_INTERVAL_MIN, RepeatDraftState, RepeatModeUi, RepeatRuleSpec,
        RepeatUiAction, RepeatUnitUi, WeekdaySet, format_repeat_chip_label, format_repeat_summary,
        parse_repeat_interval_input, render_repeat_chip, render_repeat_inspector_card,
    };

    struct RepeatCardHarness {
        state: RepeatDraftState,
        actions: Vec<RepeatUiAction>,
        chip_spec: Option<RepeatRuleSpec>,
        chip_clicked: bool,
    }

    impl App for RepeatCardHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            ui.column().w(300).p(12).gap(8).children(|ui| {
                let emitted = render_repeat_inspector_card(ui, &mut self.state);
                self.actions.extend(emitted);
                if let Some(spec) = self.chip_spec
                    && render_repeat_chip(ui, &spec, false)
                {
                    self.chip_clicked = true;
                }
            });
        }
    }

    fn new_headless_context(theme: Theme) -> Context {
        let mut ctx = Context::new(theme);
        ctx.set_locale(Locale::zh_cn());
        ctx
    }

    fn find_node_bounds(ctx: &Context, role: Role, label: &str) -> Option<AccessRect> {
        let tree = ctx.accessibility();
        tree.nodes
            .iter()
            .find(|(_, node)| node.role() == role && node.label() == Some(label))
            .and_then(|(_, node)| node.bounds())
    }

    fn find_node_value(ctx: &Context, role: Role, label: &str) -> Option<String> {
        let tree = ctx.accessibility();
        tree.nodes
            .iter()
            .find(|(_, node)| node.role() == role && node.label() == Some(label))
            .and_then(|(_, node)| node.value().map(str::to_string))
    }

    fn find_label_bounds(ctx: &Context, value: &str) -> Option<AccessRect> {
        let tree = ctx.accessibility();
        tree.nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Label && node.value() == Some(value))
            .and_then(|(_, node)| node.bounds())
    }

    fn has_label_text(ctx: &Context, text: &str) -> bool {
        find_label_bounds(ctx, text).is_some()
    }

    fn settle_frames(ctx: &mut Context, target: &mut Offscreen, app: &mut RepeatCardHarness) {
        ctx.input.pointer = None;
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.input.down = false;
        for _ in 0..2 {
            assert!(ctx.frame(target, app).drawn);
        }
    }

    fn click_node(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut RepeatCardHarness,
        role: Role,
        label: &str,
    ) {
        let bounds = find_node_bounds(ctx, role, label)
            .unwrap_or_else(|| panic!("expected node ({role:?}, '{label}') to exist"));
        let center = (
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        ctx.input.pointer = Some(center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(target, app).drawn);
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(target, app).drawn);
        settle_frames(ctx, target, app);
    }

    #[test]
    fn repeat_summary_and_chip_labels_cover_fixed_and_after_completion_modes() {
        assert_eq!(format_repeat_summary(None), "不重复");

        let weekly_fixed = RepeatRuleSpec::normalized(
            RepeatModeUi::FixedSchedule,
            1,
            RepeatUnitUi::Weeks,
            WeekdaySet::from_weekdays([Weekday::Thu, Weekday::Mon]),
            false,
        );
        assert_eq!(
            format_repeat_summary(Some(&weekly_fixed)),
            "每 1 周（周一、周四） · 按计划排期"
        );
        assert_eq!(format_repeat_chip_label(&weekly_fixed), "每周一、四");

        let after_days = RepeatRuleSpec::normalized(
            RepeatModeUi::AfterCompletion,
            3,
            RepeatUnitUi::Days,
            WeekdaySet::EMPTY,
            false,
        );
        assert_eq!(format_repeat_summary(Some(&after_days)), "完成后每 3 天");
        assert_eq!(format_repeat_chip_label(&after_days), "完成后 3 天");

        let monthly_end = RepeatRuleSpec::normalized(
            RepeatModeUi::FixedSchedule,
            1,
            RepeatUnitUi::Months,
            WeekdaySet::EMPTY,
            true,
        );
        assert_eq!(
            format_repeat_summary(Some(&monthly_end)),
            "每 1 个月（月末最后一天） · 按计划排期"
        );
        assert_eq!(format_repeat_chip_label(&monthly_end), "每月末");
    }

    #[test]
    fn repeat_rule_json_roundtrip_and_camel_case_compat() {
        let spec = RepeatRuleSpec::normalized(
            RepeatModeUi::FixedSchedule,
            2,
            RepeatUnitUi::Weeks,
            WeekdaySet::from_weekdays([Weekday::Fri, Weekday::Mon, Weekday::Wed]),
            true, // ignored outside Months
        );
        let json = spec
            .to_json_string()
            .expect("active rule should serialize to JSON");
        assert_eq!(
            json,
            r#"{"mode":"fixed_schedule","interval":2,"unit":"weeks","weekdays":["mon","wed","fri"]}"#
        );
        let decoded = RepeatRuleSpec::from_json_str(&json)
            .expect("JSON should decode cleanly")
            .expect("active rule expected");
        assert_eq!(decoded, spec);

        // Tolerant camelCase / alias parsing for cross-module compatibility.
        let camel_json =
            r#"{"repeatMode":"afterCompletion","interval":1,"unit":"month","lastDayOfMonth":true}"#;
        let camel_spec = RepeatRuleSpec::from_json_str(camel_json)
            .expect("camelCase JSON should decode cleanly")
            .expect("active rule expected");
        assert_eq!(camel_spec.mode, RepeatModeUi::AfterCompletion);
        assert_eq!(camel_spec.interval, 1);
        assert_eq!(camel_spec.unit, RepeatUnitUi::Months);
        assert!(camel_spec.month_end);
    }

    #[test]
    fn interval_validation_enforces_1_to_999_bounds() {
        assert_eq!(
            parse_repeat_interval_input("1").unwrap(),
            REPEAT_INTERVAL_MIN
        );
        assert_eq!(
            parse_repeat_interval_input("999").unwrap(),
            REPEAT_INTERVAL_MAX
        );
        assert!(parse_repeat_interval_input("0").is_err());
        assert!(parse_repeat_interval_input("1000").is_err());
        assert!(parse_repeat_interval_input("-3").is_err());
        assert!(parse_repeat_interval_input("abc").is_err());
        assert!(parse_repeat_interval_input("  ").is_err());
    }

    #[test]
    fn offscreen_mode_switching_interval_stepping_and_weekday_multiselect() {
        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(360.0, 480.0, 1.0).expect("offscreen init");
        let mut app = RepeatCardHarness {
            state: RepeatDraftState::from_rule(Some(Uuid::new_v4()), None, Some(Weekday::Mon)),
            actions: Vec::new(),
            chip_spec: None,
            chip_clicked: false,
        };
        settle_frames(&mut ctx, &mut target, &mut app);
        assert!(has_label_text(&ctx, "重复"));
        assert!(has_label_text(&ctx, "不重复"));

        // 1. Switch mode to FixedSchedule (`固定周期`)
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "重复模式：固定周期",
        );
        assert_eq!(app.state.mode, RepeatModeUi::FixedSchedule);
        assert_eq!(
            app.actions.last(),
            Some(&RepeatUiAction::ChangeRule(RepeatRuleSpec::normalized(
                RepeatModeUi::FixedSchedule,
                1,
                RepeatUnitUi::Days,
                WeekdaySet::EMPTY,
                false,
            )))
        );

        // 2. Step interval up to 2 via `+` button
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "增加重复间隔",
        );
        assert_eq!(app.state.interval, 2);
        assert_eq!(app.state.interval_text, "2");

        // 3. Switch unit to `周` (auto-seeds anchor weekday Mon)
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "重复单位：周",
        );
        assert_eq!(app.state.unit, RepeatUnitUi::Weeks);
        assert!(app.state.weekdays.contains(Weekday::Mon));

        // 4. Add Thursday to weekly multi-select
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "重复星期：周四",
        );
        assert!(app.state.weekdays.contains(Weekday::Mon));
        assert!(app.state.weekdays.contains(Weekday::Thu));
        assert_eq!(
            find_node_value(&ctx, Role::Button, "重复星期：周四").as_deref(),
            Some("已选中")
        );

        // 5. Remove Monday -> Thursday remains; trying to remove sole Thursday keeps Thursday
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "重复星期：周一",
        );
        assert!(!app.state.weekdays.contains(Weekday::Mon));
        assert!(app.state.weekdays.contains(Weekday::Thu));

        let actions_before = app.actions.len();
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "重复星期：周四",
        );
        assert!(
            app.state.weekdays.contains(Weekday::Thu),
            "at least one weekday must remain selected"
        );
        assert_eq!(app.actions.len(), actions_before);

        // 6. Switch mode to AfterCompletion (`完成后`)
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "重复模式：完成后",
        );
        assert_eq!(app.state.mode, RepeatModeUi::AfterCompletion);
        assert!(has_label_text(&ctx, "完成后每 2 周（周四）"));
    }

    #[test]
    fn offscreen_monthly_end_toggle_skip_occurrence_and_clear_actions() {
        let mut ctx = new_headless_context(Theme::dark());
        let mut target = Offscreen::new(360.0, 480.0, 1.0).expect("offscreen init");
        let existing = RepeatRuleSpec::normalized(
            RepeatModeUi::FixedSchedule,
            1,
            RepeatUnitUi::Months,
            WeekdaySet::EMPTY,
            false,
        );
        let mut app = RepeatCardHarness {
            state: RepeatDraftState::from_rule(Some(Uuid::new_v4()), Some(existing), None),
            actions: Vec::new(),
            chip_spec: Some(existing),
            chip_clicked: false,
        };
        settle_frames(&mut ctx, &mut target, &mut app);
        assert!(app.state.has_persisted_rule);
        assert!(has_label_text(&ctx, "每月"));

        // 1. Toggle month-end alignment on
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Switch,
            "月末对齐（每月最后一天）",
        );
        assert!(app.state.month_end);
        assert_eq!(
            find_node_value(&ctx, Role::Switch, "月末对齐（每月最后一天）").as_deref(),
            Some("已开启")
        );
        assert!(has_label_text(
            &ctx,
            "每 1 个月（月末最后一天） · 按计划排期"
        ));

        // 2. Click `跳过本次`
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "跳过本次重复",
        );
        assert!(app.actions.contains(&RepeatUiAction::SkipCurrentOccurrence));

        // 3. Click `清除重复`
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "清除重复规则",
        );
        assert_eq!(app.state.mode, RepeatModeUi::None);
        assert!(!app.state.has_persisted_rule);
        assert_eq!(app.actions.last(), Some(&RepeatUiAction::ClearRule));
    }

    #[test]
    fn offscreen_repeat_chip_renders_and_handles_click() {
        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(360.0, 240.0, 1.0).expect("offscreen init");
        let spec = RepeatRuleSpec::normalized(
            RepeatModeUi::AfterCompletion,
            3,
            RepeatUnitUi::Days,
            WeekdaySet::EMPTY,
            false,
        );
        let mut app = RepeatCardHarness {
            state: RepeatDraftState::default(),
            actions: Vec::new(),
            chip_spec: Some(spec),
            chip_clicked: false,
        };
        settle_frames(&mut ctx, &mut target, &mut app);
        assert!(has_label_text(&ctx, "完成后 3 天"));

        let chip_bounds =
            find_label_bounds(&ctx, "完成后 3 天").expect("repeat chip label should be laid out");
        let center = (
            ((chip_bounds.x0 + chip_bounds.x1) / 2.0) as f32,
            ((chip_bounds.y0 + chip_bounds.y1) / 2.0) as f32,
        );
        ctx.input.pointer = Some(center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(app.chip_clicked);
    }

    #[test]
    fn offscreen_manual_interval_input_commits_valid_and_reverts_invalid() {
        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(360.0, 480.0, 1.0).expect("offscreen init");
        let existing = RepeatRuleSpec::normalized(
            RepeatModeUi::FixedSchedule,
            1,
            RepeatUnitUi::Days,
            WeekdaySet::EMPTY,
            false,
        );
        let mut app = RepeatCardHarness {
            state: RepeatDraftState::from_rule(Some(Uuid::new_v4()), Some(existing), None),
            actions: Vec::new(),
            chip_spec: None,
            chip_clicked: false,
        };
        settle_frames(&mut ctx, &mut target, &mut app);

        // Focus interval TextInput, replace with "14", and press Enter
        let input_bounds = find_node_bounds(&ctx, Role::TextInput, "重复间隔数值")
            .expect("interval text input should exist");
        let center = (
            ((input_bounds.x0 + input_bounds.x1) / 2.0) as f32,
            ((input_bounds.y0 + input_bounds.y1) / 2.0) as f32,
        );
        ctx.input.pointer = Some(center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Select-all + replace with "14" + submit Enter
        ctx.input.pointer = None;
        ctx.input.keys.push(cpui::Key::SelectAll);
        ctx.input.keys.push(cpui::Key::Backspace);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.text.push_str("14");
        ctx.input.keys.push(cpui::Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        settle_frames(&mut ctx, &mut target, &mut app);

        assert_eq!(app.state.interval, 14);
        assert_eq!(app.state.interval_text, "14");
        assert_eq!(
            app.actions.last(),
            Some(&RepeatUiAction::ChangeRule(RepeatRuleSpec::normalized(
                RepeatModeUi::FixedSchedule,
                14,
                RepeatUnitUi::Days,
                WeekdaySet::EMPTY,
                false,
            )))
        );

        // Type invalid "0" and submit -> reverts to 14 and reports validation error
        ctx.input.keys.push(cpui::Key::SelectAll);
        ctx.input.keys.push(cpui::Key::Backspace);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.text.push('0');
        ctx.input.keys.push(cpui::Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        settle_frames(&mut ctx, &mut target, &mut app);

        assert_eq!(app.state.interval, 14);
        assert_eq!(app.state.interval_text, "14");
        assert!(matches!(
            app.actions.last(),
            Some(RepeatUiAction::ReportValidationError(_))
        ));
    }

    #[test]
    fn draft_sync_preserves_focused_interval_and_resets_on_task_switch() {
        let id_a = Uuid::new_v4();
        let id_b = Uuid::new_v4();
        let rule_a = RepeatRuleSpec::normalized(
            RepeatModeUi::FixedSchedule,
            2,
            RepeatUnitUi::Days,
            WeekdaySet::EMPTY,
            false,
        );
        let rule_b = RepeatRuleSpec::normalized(
            RepeatModeUi::AfterCompletion,
            5,
            RepeatUnitUi::Years,
            WeekdaySet::EMPTY,
            false,
        );

        let mut draft = RepeatDraftState::from_rule(Some(id_a), Some(rule_a), None);
        draft.interval_was_focused = true;
        draft.interval_text = "99".to_string();

        // Same task while focused must not clobber user's in-progress buffer.
        draft.sync_from_rule(id_a, Some(rule_a), None);
        assert_eq!(draft.interval_text, "99");

        // Switching to a different task resets buffer & focus flag cleanly.
        draft.sync_from_rule(id_b, Some(rule_b), None);
        assert_eq!(draft.task_id, Some(id_b));
        assert!(!draft.interval_was_focused);
        assert_eq!(draft.mode, RepeatModeUi::AfterCompletion);
        assert_eq!(draft.interval, 5);
        assert_eq!(draft.interval_text, "5");
        assert_eq!(draft.unit, RepeatUnitUi::Years);
    }

    #[test]
    fn repeat_spec_and_core_repeat_rule_roundtrip_losslessly() {
        let cases = [
            RepeatRuleSpec::normalized(
                RepeatModeUi::FixedSchedule,
                1,
                RepeatUnitUi::Days,
                WeekdaySet::EMPTY,
                false,
            ),
            RepeatRuleSpec::normalized(
                RepeatModeUi::FixedSchedule,
                2,
                RepeatUnitUi::Weeks,
                WeekdaySet::from_weekdays([Weekday::Mon, Weekday::Wed, Weekday::Fri]),
                false,
            ),
            RepeatRuleSpec::normalized(
                RepeatModeUi::FixedSchedule,
                1,
                RepeatUnitUi::Months,
                WeekdaySet::EMPTY,
                true,
            ),
            RepeatRuleSpec::normalized(
                RepeatModeUi::AfterCompletion,
                3,
                RepeatUnitUi::Months,
                WeekdaySet::EMPTY,
                false,
            ),
            RepeatRuleSpec::normalized(
                RepeatModeUi::AfterCompletion,
                2,
                RepeatUnitUi::Years,
                WeekdaySet::EMPTY,
                false,
            ),
        ];

        for spec in cases {
            let core = spec
                .to_core_rule()
                .expect("conversion to core RepeatRule must succeed")
                .expect("active mode must yield Some(RepeatRule)");
            let roundtrip = RepeatRuleSpec::from_core_rule(&core);
            assert_eq!(roundtrip, spec);
        }

        let none_spec = RepeatRuleSpec::normalized(
            RepeatModeUi::None,
            1,
            RepeatUnitUi::Days,
            WeekdaySet::EMPTY,
            false,
        );
        assert_eq!(none_spec.to_core_rule().unwrap(), None);

        // Anchor days other than 31 (e.g. 30th for monthly, 29th for yearly) also roundtrip losslessly.
        let anchored_month = fovea_core::RepeatRule {
            anchor: fovea_core::RepeatAnchor::FixedSchedule,
            unit: fovea_core::RepeatUnit::Months,
            interval: 1,
            weekdays: Vec::new(),
            anchor_day: Some(30),
            ..fovea_core::RepeatRule::default()
        };
        let anchored_spec = RepeatRuleSpec::from_core_rule(&anchored_month);
        assert_eq!(anchored_spec.anchor_day(), Some(30));
        assert!(!anchored_spec.month_end);
        assert_eq!(
            anchored_spec.to_core_rule().unwrap(),
            Some(anchored_month.clone())
        );

        let anchored_year = fovea_core::RepeatRule {
            anchor: fovea_core::RepeatAnchor::FixedSchedule,
            unit: fovea_core::RepeatUnit::Years,
            interval: 1,
            weekdays: Vec::new(),
            anchor_day: Some(29),
            ..fovea_core::RepeatRule::default()
        };
        let year_spec = RepeatRuleSpec::from_core_rule(&anchored_year);
        assert_eq!(year_spec.anchor_day(), Some(29));
        assert!(!year_spec.month_end);
        assert_eq!(year_spec.to_core_rule().unwrap(), Some(anchored_year));

        // JSON roundtrip preserves non-31 anchor_day for Months and Years.
        let json_month = anchored_spec
            .to_json_string()
            .expect("anchored monthly spec should serialize");
        let decoded_month = RepeatRuleSpec::from_json_str(&json_month)
            .expect("JSON should parse")
            .expect("active rule expected");
        assert_eq!(decoded_month, anchored_spec);
        assert_eq!(decoded_month.anchor_day(), Some(30));
    }

    #[test]
    fn offscreen_editing_interval_and_mode_preserves_short_month_anchor_day_and_computes_apr_30() {
        use chrono::NaiveDate;
        use fovea_core::{RepeatAnchor, RepeatRule, RepeatUnit, normalize_due_at};

        use super::{draft_from_core_rule, draft_to_core_rule};

        // Regression test for P2 #10:
        // Task originally due Jan 30 with fixed monthly repeat -> completed to 2026-02-28
        // with persisted `anchor_day = Some(30)`.
        let persisted_rule = RepeatRule {
            anchor: RepeatAnchor::FixedSchedule,
            unit: RepeatUnit::Months,
            interval: 1,
            weekdays: Vec::new(),
            anchor_day: Some(30),
            ..RepeatRule::default()
        };

        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(360.0, 480.0, 1.0).expect("offscreen init");
        let mut draft = draft_from_core_rule(Some(&persisted_rule));
        draft.task_id = Some(Uuid::new_v4());
        draft.anchor_weekday = Some(Weekday::Sat);
        assert_eq!(draft.anchor_day(), Some(30));
        assert!(!draft.month_end);

        let mut app = RepeatCardHarness {
            state: draft,
            actions: Vec::new(),
            chip_spec: None,
            chip_clicked: false,
        };
        settle_frames(&mut ctx, &mut target, &mut app);

        // 1. Edit interval from 1 -> 2 via `+` stepper in the inspector card.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "增加重复间隔",
        );
        assert_eq!(app.state.interval, 2);
        assert_eq!(app.state.anchor_day(), Some(30));

        let emitted_spec = match app.actions.last() {
            Some(RepeatUiAction::ChangeRule(spec)) => *spec,
            other => panic!("expected ChangeRule after interval increment, got {other:?}"),
        };
        assert_eq!(emitted_spec.interval, 2);
        assert_eq!(emitted_spec.unit, RepeatUnitUi::Months);
        assert_eq!(emitted_spec.anchor_day(), Some(30));

        // 2. Both `spec.to_core_rule()` and `draft_to_core_rule(&draft, Some(28))` must preserve
        //    `anchor_day == Some(30)` instead of dropping it or overwriting it with Feb 28.
        let from_spec = emitted_spec
            .to_core_rule()
            .expect("valid rule")
            .expect("active rule");
        let from_draft = draft_to_core_rule(&app.state, Some(28))
            .expect("valid rule")
            .expect("active rule");
        assert_eq!(from_spec, from_draft);
        assert_eq!(from_draft.interval, 2);
        assert_eq!(from_draft.anchor_day, Some(30));

        // 3. Advancing from 2026-02-28 by 2 months with preserved anchor_day=30 yields 2026-04-30
        //    (NOT 2026-04-28!).
        let feb_28_due = normalize_due_at("2026-02-28").expect("valid due date");
        let now_local = NaiveDate::from_ymd_opt(2026, 2, 28)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        let next = from_draft
            .compute_next_schedule(None, Some(&feb_28_due), now_local)
            .expect("next schedule should compute cleanly");
        assert_eq!(
            next.due_at.expect("next due_at expected").date(),
            NaiveDate::from_ymd_opt(2026, 4, 30).unwrap()
        );
        assert_eq!(next.next_rule.anchor_day, Some(30));

        // 4. Switching mode FixedSchedule <-> AfterCompletion while unit stays Months preserves anchor_day.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "重复模式：完成后",
        );
        assert_eq!(app.state.mode, RepeatModeUi::AfterCompletion);
        assert_eq!(app.state.anchor_day(), Some(30));
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "重复模式：固定周期",
        );
        assert_eq!(app.state.mode, RepeatModeUi::FixedSchedule);
        assert_eq!(app.state.anchor_day(), Some(30));

        // 5. Switching Months -> Years preserves anchor_day; switching to Days/Weeks clears it.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "重复单位：年",
        );
        assert_eq!(app.state.unit, RepeatUnitUi::Years);
        assert_eq!(app.state.anchor_day(), Some(30));

        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "重复单位：周",
        );
        assert_eq!(app.state.unit, RepeatUnitUi::Weeks);
        assert_eq!(app.state.anchor_day(), None);
        let weekly_core = draft_to_core_rule(&app.state, Some(30))
            .expect("valid weekly rule")
            .expect("active weekly rule");
        assert_eq!(weekly_core.anchor_day, None);
    }

    #[test]
    fn anchor_day_cleared_on_unit_days_or_clear_rule_and_fallback_used_when_unset() {
        use fovea_core::{RepeatAnchor, RepeatUnit};

        use super::draft_to_core_rule;

        let mut draft = RepeatDraftState::from_rule(
            Some(Uuid::new_v4()),
            Some(RepeatRuleSpec::normalized(
                RepeatModeUi::FixedSchedule,
                1,
                RepeatUnitUi::Months,
                WeekdaySet::EMPTY,
                false,
            )),
            None,
        )
        .with_anchor_day(Some(30));
        assert_eq!(draft.anchor_day(), Some(30));

        // Clearing anchor_day explicitly lets fallback_anchor_day populate a new monthly rule.
        draft.set_anchor_day(None);
        assert_eq!(draft.anchor_day(), None);
        let with_fallback = draft_to_core_rule(&draft, Some(29))
            .expect("valid rule")
            .expect("active rule");
        assert_eq!(with_fallback.anchor, RepeatAnchor::FixedSchedule);
        assert_eq!(with_fallback.unit, RepeatUnit::Months);
        assert_eq!(with_fallback.anchor_day, Some(29));

        // Switching to Days clears anchor_day via `set_anchor_day` and `current_rule`.
        draft.set_anchor_day(Some(30));
        assert_eq!(draft.anchor_day(), Some(30));
        draft.unit = RepeatUnitUi::Days;
        assert_eq!(draft.anchor_day(), None);
        assert_eq!(draft.current_rule().unwrap().anchor_day(), None);
        assert_eq!(
            draft_to_core_rule(&draft, Some(30))
                .unwrap()
                .unwrap()
                .anchor_day,
            None
        );

        // Clearing repeat rule via UI clears anchor_day.
        let mut ctx = new_headless_context(Theme::dark());
        let mut target = Offscreen::new(360.0, 480.0, 1.0).expect("offscreen init");
        let monthly = RepeatRuleSpec::normalized(
            RepeatModeUi::FixedSchedule,
            1,
            RepeatUnitUi::Months,
            WeekdaySet::EMPTY,
            false,
        )
        .with_anchor_day(Some(30));
        let mut app = RepeatCardHarness {
            state: RepeatDraftState::from_rule(Some(Uuid::new_v4()), Some(monthly), None),
            actions: Vec::new(),
            chip_spec: None,
            chip_clicked: false,
        };
        settle_frames(&mut ctx, &mut target, &mut app);
        assert_eq!(app.state.anchor_day(), Some(30));

        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "清除重复规则",
        );
        assert_eq!(app.state.mode, RepeatModeUi::None);
        assert_eq!(app.state.anchor_day, None);
        assert_eq!(app.state.anchor_day(), None);
        assert_eq!(draft_to_core_rule(&app.state, Some(30)).unwrap(), None);
    }

    #[test]
    fn opt22_repeat_rule_spec_json_and_core_roundtrip_with_end_condition_and_catch_up() {
        use chrono::NaiveDate;
        use fovea_core::RepeatEndCondition;

        let until = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        let spec_count = RepeatRuleSpec::normalized(
            RepeatModeUi::FixedSchedule,
            2,
            RepeatUnitUi::Weeks,
            WeekdaySet::from_weekdays([Weekday::Mon, Weekday::Thu]),
            false,
        )
        .with_catch_up_automatically(false)
        .with_end_condition(Some(RepeatEndCondition::RemainingOccurrences(4)));

        let core = spec_count.to_core_rule().unwrap().unwrap();
        assert!(!core.catch_up_automatically);
        assert_eq!(
            core.end_condition,
            Some(RepeatEndCondition::RemainingOccurrences(4))
        );
        assert_eq!(RepeatRuleSpec::from_core_rule(&core), spec_count);

        let json = spec_count.to_json_string().unwrap();
        assert_eq!(
            RepeatRuleSpec::from_json_str(&json).unwrap(),
            Some(spec_count)
        );
        let summary = format_repeat_summary(Some(&spec_count));
        assert!(summary.contains("逐期补完"), "summary: {summary}");
        assert!(summary.contains("剩余 4 次"), "summary: {summary}");

        let spec_until = RepeatRuleSpec::normalized(
            RepeatModeUi::FixedSchedule,
            1,
            RepeatUnitUi::Days,
            WeekdaySet::EMPTY,
            false,
        )
        .with_end_condition(Some(RepeatEndCondition::UntilDate(until)));
        let json_until = spec_until.to_json_string().unwrap();
        assert_eq!(
            RepeatRuleSpec::from_json_str(&json_until).unwrap(),
            Some(spec_until)
        );
        assert!(format_repeat_summary(Some(&spec_until)).contains("截至 2026-12-31"));
    }

    #[test]
    fn opt22_repeat_ui_offscreen_catch_up_toggle_and_end_condition_controls() {
        use fovea_core::RepeatEndCondition;

        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(360.0, 560.0, 1.0).expect("offscreen init");
        let existing = RepeatRuleSpec::normalized(
            RepeatModeUi::FixedSchedule,
            1,
            RepeatUnitUi::Days,
            WeekdaySet::EMPTY,
            false,
        );
        let mut app = RepeatCardHarness {
            state: RepeatDraftState::from_rule(Some(Uuid::new_v4()), Some(existing), None),
            actions: Vec::new(),
            chip_spec: None,
            chip_clicked: false,
        };
        settle_frames(&mut ctx, &mut target, &mut app);

        // 1. Toggle `重复逾期自动追赶` off -> emits ChangeRule with catch_up_automatically = false.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Switch,
            "重复逾期自动追赶",
        );
        assert!(!app.state.catch_up_automatically);
        assert!(matches!(
            app.actions.last(),
            Some(RepeatUiAction::ChangeRule(spec)) if !spec.catch_up_automatically
        ));

        // 2. Select `次数` end condition and increment count (5 -> 6).
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "重复结束条件：次数",
        );
        assert_eq!(
            app.state.current_end_condition(),
            Some(RepeatEndCondition::RemainingOccurrences(5))
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "增加重复剩余次数",
        );
        assert_eq!(
            app.state.current_end_condition(),
            Some(RepeatEndCondition::RemainingOccurrences(6))
        );

        // 3. Switch to `截止日` end condition -> sets an UntilDate.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "重复结束条件：截止日",
        );
        assert!(matches!(
            app.state.current_end_condition(),
            Some(RepeatEndCondition::UntilDate(_))
        ));

        // 4. Switch back to `永不` -> clears end_condition.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "重复结束条件：永不",
        );
        assert_eq!(app.state.current_end_condition(), None);
    }

    #[test]
    fn opt29_inline_repeat_and_estimate_popover_offscreen_interactions() {
        use super::{
            InlineEstimatePopoverAction, InlineRepeatOrEstimateAction,
            render_inline_repeat_and_estimate_popover,
        };
        use crate::theme::Palette;

        struct PopoverHarness {
            minutes: Option<u32>,
            estimate_draft: String,
            estimate_focused: bool,
            repeat: RepeatDraftState,
            actions: Vec<InlineRepeatOrEstimateAction>,
        }

        impl App for PopoverHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let palette = Palette::from_theme(&ui.theme());
                ui.column().w(320).p(8).children(|ui| {
                    let acts = render_inline_repeat_and_estimate_popover(
                        ui,
                        &palette,
                        self.minutes,
                        &mut self.estimate_draft,
                        &mut self.estimate_focused,
                        &mut self.repeat,
                    );
                    for a in &acts {
                        if let InlineRepeatOrEstimateAction::Estimate(
                            InlineEstimatePopoverAction::SetMinutes(m),
                        ) = a
                        {
                            self.minutes = *m;
                        }
                    }
                    self.actions.extend(acts);
                });
            }
        }

        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(340.0, 620.0, 1.5).expect("150% DPI offscreen");
        let mut app = PopoverHarness {
            minutes: None,
            estimate_draft: String::new(),
            estimate_focused: false,
            repeat: RepeatDraftState::default(),
            actions: Vec::new(),
        };
        for _ in 0..4 {
            assert!(ctx.frame(&mut target, &mut app).drawn);
        }

        // Click `行内预计时长：30 分钟`
        let b30 = find_node_bounds(&ctx, Role::Button, "行内预计时长：30 分钟")
            .expect("30m preset button");
        let center = (
            ((b30.x0 + b30.x1) / 2.0) as f32,
            ((b30.y0 + b30.y1) / 2.0) as f32,
        );
        ctx.input.pointer = Some(center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.pointer = None;
        ctx.input.pressed = false;
        ctx.input.released = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.minutes, Some(30));

        // 30 idle frames maintain repaint == false.
        for _ in 0..4 {
            let _ = ctx.frame(&mut target, &mut app);
        }
        for frame_idx in 0..30 {
            let out = ctx.frame(&mut target, &mut app);
            assert!(out.drawn);
            assert!(
                !out.repaint,
                "frame #{frame_idx}: inline repeat/estimate popover must settle"
            );
        }
    }
}
