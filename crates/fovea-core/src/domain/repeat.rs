//! Structured repeating task rules (`F-42` fixed schedule & `F-43` after completion).
//!
//! Rules are serialized as compact JSON in `tasks.repeat_rule` and evaluated purely in Rust
//! with month-end anti-drift anchoring, leap-year safety, and overdue anti-storm skipping.

use std::collections::BTreeSet;

use chrono::{Datelike, NaiveDate, NaiveDateTime, TimeDelta, Timelike, Weekday};
use serde::{Deserialize, Serialize};

use crate::domain::time::{FloatingLocalDateTime, ScheduleKind};
use crate::error::{CoreError, CoreResult};

/// Anchoring mode for calculating the next occurrence of a repeating task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepeatAnchor {
    /// `F-42`: Advance from the task's scheduled `due_at` / `defer_at`, skipping past
    /// already-elapsed overdue periods so completing an overdue task never spawns a storm.
    #[default]
    FixedSchedule,
    /// `F-43`: Advance from the actual local completion (or skip) timestamp.
    AfterCompletion,
}

/// Calendar unit for repeat intervals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepeatUnit {
    #[default]
    Days,
    Weeks,
    Months,
    Years,
}

impl RepeatUnit {
    /// Simplified Chinese label used in human-readable rule summaries.
    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::Days => "天",
            Self::Weeks => "周",
            Self::Months => "个月",
            Self::Years => "年",
        }
    }
}

/// Day of the week for weekly repeat schedules (ordered Monday through Sunday).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepeatWeekday {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

impl RepeatWeekday {
    /// Converts from `chrono::Weekday`.
    pub const fn from_chrono(weekday: Weekday) -> Self {
        match weekday {
            Weekday::Mon => Self::Mon,
            Weekday::Tue => Self::Tue,
            Weekday::Wed => Self::Wed,
            Weekday::Thu => Self::Thu,
            Weekday::Fri => Self::Fri,
            Weekday::Sat => Self::Sat,
            Weekday::Sun => Self::Sun,
        }
    }

    /// Zero-based day index from Monday (`Mon = 0 .. Sun = 6`).
    pub const fn num_days_from_monday(self) -> i64 {
        match self {
            Self::Mon => 0,
            Self::Tue => 1,
            Self::Wed => 2,
            Self::Thu => 3,
            Self::Fri => 4,
            Self::Sat => 5,
            Self::Sun => 6,
        }
    }

    /// Simplified Chinese short weekday label.
    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::Mon => "周一",
            Self::Tue => "周二",
            Self::Wed => "周三",
            Self::Thu => "周四",
            Self::Fri => "周五",
            Self::Sat => "周六",
            Self::Sun => "周日",
        }
    }

    /// Parses an RFC 5545 two-letter weekday token (`MO`, `TU`, `WE`, `TH`, `FR`, `SA`, `SU`),
    /// case-insensitively.
    pub fn from_ical_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "MO" => Some(Self::Mon),
            "TU" => Some(Self::Tue),
            "WE" => Some(Self::Wed),
            "TH" => Some(Self::Thu),
            "FR" => Some(Self::Fri),
            "SA" => Some(Self::Sat),
            "SU" => Some(Self::Sun),
            _ => None,
        }
    }
}

/// Optional termination condition for a repeating task series (`OPT-22`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepeatEndCondition {
    /// Stop spawning successors once the remaining occurrence count decrements to zero
    /// (`RemainingOccurrences(3)` allows 3 total completions: `3 -> 2 -> 1 -> stop`).
    RemainingOccurrences(u32),
    /// Stop spawning successors when the computed next occurrence's anchor date is strictly after
    /// this inclusive local calendar date.
    UntilDate(NaiveDate),
}

const fn default_catch_up_automatically() -> bool {
    true
}

const fn is_true(value: &bool) -> bool {
    *value
}

/// Structured recurrence rule persisted as JSON in `tasks.repeat_rule`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepeatRule {
    pub anchor: RepeatAnchor,
    pub unit: RepeatUnit,
    /// Positive repeat step (`>= 1`).
    pub interval: u32,
    /// Optional selected weekdays when `unit == RepeatUnit::Weeks` (e.g. Mon/Wed/Fri).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub weekdays: Vec<RepeatWeekday>,
    /// Optional day-of-month anchor (`1..=31`) for `Months` / `Years` rules so month-end dates
    /// (such as Jan 31 -> Feb 28/29 -> Mar 31) never drift downward across short months.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_day: Option<u8>,
    /// Optional termination condition (`RemainingOccurrences` or `UntilDate`, `OPT-22`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_condition: Option<RepeatEndCondition>,
    /// When `true` (default), overdue `FixedSchedule` tasks jump past elapsed periods straight to
    /// the next future occurrence (anti-storm catch-up). When `false`, completing an overdue
    /// fixed-schedule task advances by exactly one cycle (`+1` period) to step through missed
    /// occurrences sequentially (`OPT-22`).
    #[serde(
        default = "default_catch_up_automatically",
        skip_serializing_if = "is_true"
    )]
    pub catch_up_automatically: bool,
}

impl Default for RepeatRule {
    fn default() -> Self {
        Self {
            anchor: RepeatAnchor::FixedSchedule,
            unit: RepeatUnit::Days,
            interval: 1,
            weekdays: Vec::new(),
            anchor_day: None,
            end_condition: None,
            catch_up_automatically: true,
        }
    }
}

/// Computed schedule dates and preserved rule for the newly spawned next occurrence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextRepeatSchedule {
    pub defer_at: Option<FloatingLocalDateTime>,
    /// Synchronously advanced planned timestamp when the repeating task carries `planned_at` (`OPT-22`).
    pub planned_at: Option<FloatingLocalDateTime>,
    pub due_at: Option<FloatingLocalDateTime>,
    /// Normalized rule to persist on the next occurrence (preserving `anchor_day`,
    /// `catch_up_automatically`, and decremented `end_condition`).
    pub next_rule: RepeatRule,
}

impl RepeatRule {
    /// Creates a new repeat rule without weekday constraints, day anchor, or end condition.
    pub fn new(anchor: RepeatAnchor, unit: RepeatUnit, interval: u32) -> CoreResult<Self> {
        Self {
            anchor,
            unit,
            interval,
            weekdays: Vec::new(),
            anchor_day: None,
            end_condition: None,
            catch_up_automatically: true,
        }
        .normalized()
    }

    /// Creates a weekly repeat rule constrained to specific days of the week.
    pub fn weekly_on(
        anchor: RepeatAnchor,
        interval: u32,
        weekdays: impl IntoIterator<Item = RepeatWeekday>,
    ) -> CoreResult<Self> {
        Self {
            anchor,
            unit: RepeatUnit::Weeks,
            interval,
            weekdays: weekdays.into_iter().collect(),
            anchor_day: None,
            end_condition: None,
            catch_up_automatically: true,
        }
        .normalized()
    }

    /// Returns a copy of this rule with `end_condition` updated.
    pub fn with_end_condition(mut self, end_condition: Option<RepeatEndCondition>) -> Self {
        self.end_condition = end_condition;
        self
    }

    /// Returns a copy of this rule with `catch_up_automatically` updated.
    pub fn with_catch_up_automatically(mut self, catch_up_automatically: bool) -> Self {
        self.catch_up_automatically = catch_up_automatically;
        self
    }

    /// Validates invariants and returns a normalized copy (sorted, deduplicated `weekdays`).
    pub fn normalized(&self) -> CoreResult<Self> {
        if self.interval == 0 {
            return Err(CoreError::Validation(
                "repeat rule interval must be at least 1".to_string(),
            ));
        }

        if let Some(day) = self.anchor_day
            && !(1..=31).contains(&day)
        {
            return Err(CoreError::Validation(format!(
                "repeat rule anchor_day must be in 1..=31, got {day}"
            )));
        }

        if !self.weekdays.is_empty() && self.unit != RepeatUnit::Weeks {
            return Err(CoreError::Validation(
                "repeat rule weekdays are only valid when unit is 'weeks'".to_string(),
            ));
        }

        let weekdays: Vec<RepeatWeekday> = self
            .weekdays
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        Ok(Self {
            anchor: self.anchor,
            unit: self.unit,
            interval: self.interval,
            weekdays,
            anchor_day: self.anchor_day,
            end_condition: self.end_condition,
            catch_up_automatically: self.catch_up_automatically,
        })
    }

    /// Serializes a validated/normalized rule into canonical JSON for storage in `tasks.repeat_rule`.
    pub fn to_json_string(&self) -> CoreResult<String> {
        let norm = self.normalized()?;
        Ok(serde_json::to_string(&norm)?)
    }

    /// Parses and validates a JSON string from `tasks.repeat_rule`.
    pub fn from_json_str(raw: &str) -> CoreResult<Self> {
        let parsed: Self = serde_json::from_str(raw.trim()).map_err(|err| {
            CoreError::Validation(format!("invalid repeat_rule JSON '{raw}': {err}"))
        })?;
        parsed.normalized()
    }

    /// Parses a legacy/iCalendar `RRULE` string (optionally prefixed with `RRULE:`),
    /// supporting case-insensitive `FREQ=DAILY|WEEKLY|MONTHLY|YEARLY`, `INTERVAL=<u32>`,
    /// `BYDAY=MO,TU,WE,TH,FR,SA,SU`, `BYMONTHDAY=<1..=31>`, and optional
    /// `FOVEA_MODE=FIXED_SCHEDULE|AFTER_COMPLETION` (default `FixedSchedule`).
    pub fn from_rrule_str(raw: &str) -> CoreResult<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(CoreError::Validation(
                "repeat_rule RRULE must not be empty".to_string(),
            ));
        }
        let body = if trimmed.len() >= 6 && trimmed[..6].eq_ignore_ascii_case("RRULE:") {
            trimmed[6..].trim()
        } else {
            trimmed
        };
        if body.is_empty() {
            return Err(CoreError::Validation(format!(
                "invalid repeat_rule RRULE '{raw}'"
            )));
        }

        let mut unit: Option<RepeatUnit> = None;
        let mut interval: u32 = 1;
        let mut weekdays: Vec<RepeatWeekday> = Vec::new();
        let mut anchor = RepeatAnchor::FixedSchedule;
        let mut anchor_day: Option<u8> = None;
        let mut end_condition: Option<RepeatEndCondition> = None;
        let mut catch_up_automatically = true;

        for part in body.split(';') {
            let segment = part.trim();
            if segment.is_empty() {
                continue;
            }
            let Some((raw_key, raw_val)) = segment.split_once('=') else {
                return Err(CoreError::Validation(format!(
                    "invalid RRULE segment '{segment}' in '{raw}'"
                )));
            };
            let key = raw_key.trim().to_ascii_uppercase();
            let val = raw_val.trim();
            match key.as_str() {
                "FREQ" => {
                    unit = Some(match val.to_ascii_uppercase().as_str() {
                        "DAILY" => RepeatUnit::Days,
                        "WEEKLY" => RepeatUnit::Weeks,
                        "MONTHLY" => RepeatUnit::Months,
                        "YEARLY" => RepeatUnit::Years,
                        other => {
                            return Err(CoreError::Validation(format!(
                                "unsupported RRULE FREQ '{other}'"
                            )));
                        }
                    });
                }
                "INTERVAL" => {
                    interval = val.parse::<u32>().map_err(|_| {
                        CoreError::Validation(format!("invalid RRULE INTERVAL '{val}'"))
                    })?;
                }
                "BYDAY" => {
                    if val.is_empty() {
                        return Err(CoreError::Validation(
                            "RRULE BYDAY must not be empty".to_string(),
                        ));
                    }
                    for code in val.split(',') {
                        let wd = RepeatWeekday::from_ical_code(code).ok_or_else(|| {
                            CoreError::Validation(format!("invalid RRULE BYDAY token '{code}'"))
                        })?;
                        weekdays.push(wd);
                    }
                }
                "BYMONTHDAY" => {
                    let day = val.parse::<u8>().map_err(|_| {
                        CoreError::Validation(format!("invalid RRULE BYMONTHDAY '{val}'"))
                    })?;
                    anchor_day = Some(day);
                }
                "COUNT" => {
                    let count = val.parse::<u32>().map_err(|_| {
                        CoreError::Validation(format!("invalid RRULE COUNT '{val}'"))
                    })?;
                    end_condition = Some(RepeatEndCondition::RemainingOccurrences(count));
                }
                "UNTIL" => {
                    let date_part = val.split('T').next().unwrap_or(val);
                    let parsed = NaiveDate::parse_from_str(date_part, "%Y%m%d")
                        .or_else(|_| NaiveDate::parse_from_str(date_part, "%Y-%m-%d"))
                        .map_err(|_| {
                            CoreError::Validation(format!("invalid RRULE UNTIL '{val}'"))
                        })?;
                    end_condition = Some(RepeatEndCondition::UntilDate(parsed));
                }
                "FOVEA_MODE" => {
                    anchor = match val.to_ascii_uppercase().as_str() {
                        "AFTER_COMPLETION" => RepeatAnchor::AfterCompletion,
                        "FIXED_SCHEDULE" => RepeatAnchor::FixedSchedule,
                        other => {
                            return Err(CoreError::Validation(format!(
                                "invalid RRULE FOVEA_MODE '{other}'"
                            )));
                        }
                    };
                }
                "FOVEA_CATCH_UP" => {
                    catch_up_automatically = match val.to_ascii_uppercase().as_str() {
                        "1" | "TRUE" | "YES" => true,
                        "0" | "FALSE" | "NO" => false,
                        other => {
                            return Err(CoreError::Validation(format!(
                                "invalid RRULE FOVEA_CATCH_UP '{other}'"
                            )));
                        }
                    };
                }
                other => {
                    return Err(CoreError::Validation(format!(
                        "unsupported RRULE parameter '{other}'"
                    )));
                }
            }
        }

        let unit = unit.ok_or_else(|| {
            CoreError::Validation(format!("RRULE missing required FREQ in '{raw}'"))
        })?;

        Self {
            anchor,
            unit,
            interval,
            weekdays,
            anchor_day,
            end_condition,
            catch_up_automatically,
        }
        .normalized()
    }

    /// Strict parser accepting either canonical JSON or supported iCalendar `RRULE` syntax.
    pub fn parse_str(raw: &str) -> CoreResult<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(CoreError::Validation(
                "repeat_rule string must not be empty".to_string(),
            ));
        }
        Self::from_json_str(trimmed).or_else(|json_err| {
            Self::from_rrule_str(trimmed).map_err(|rrule_err| {
                CoreError::Validation(format!(
                    "invalid repeat_rule '{raw}': neither valid JSON ({json_err}) nor valid RRULE ({rrule_err})"
                ))
            })
        })
    }

    /// Lossy database-read decoder: accepts valid JSON or supported iCalendar `RRULE` strings,
    /// returning `None` instead of failing on unrecognized legacy or corrupted text so opening
    /// upgraded workspaces is never blocked by a single legacy `tasks.repeat_rule` value.
    pub fn from_persisted_lossy(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        Self::from_json_str(trimmed)
            .ok()
            .or_else(|| Self::from_rrule_str(trimmed).ok())
    }

    /// Formats a human-readable Simplified Chinese summary for UI cards and the inspector, e.g.:
    /// - `"每 1 周（周一、周四）· 固定周期"`
    /// - `"完成后每 3 天"`
    pub fn summary_zh(&self) -> String {
        let unit_zh = self.unit.label_zh();
        let weekday_suffix = if self.unit == RepeatUnit::Weeks && !self.weekdays.is_empty() {
            let mut sorted: Vec<RepeatWeekday> = self
                .weekdays
                .iter()
                .copied()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            sorted.sort();
            let joined = sorted
                .iter()
                .map(|w| w.label_zh())
                .collect::<Vec<_>>()
                .join("、");
            format!("（{joined}）")
        } else {
            String::new()
        };

        let mut summary = match self.anchor {
            RepeatAnchor::FixedSchedule => {
                if weekday_suffix.is_empty() {
                    format!("每 {} {} · 固定周期", self.interval, unit_zh)
                } else {
                    format!(
                        "每 {} {}{}· 固定周期",
                        self.interval, unit_zh, weekday_suffix
                    )
                }
            }
            RepeatAnchor::AfterCompletion => {
                format!("完成后每 {} {}{}", self.interval, unit_zh, weekday_suffix)
            }
        };

        if self.anchor == RepeatAnchor::FixedSchedule && !self.catch_up_automatically {
            summary.push_str(" · 逐期补完");
        }
        if let Some(cond) = self.end_condition {
            match cond {
                RepeatEndCondition::RemainingOccurrences(n) => {
                    summary.push_str(&format!(" · 剩余 {n} 次"));
                }
                RepeatEndCondition::UntilDate(date) => {
                    summary.push_str(&format!(" · 截至 {}", date.format("%Y-%m-%d")));
                }
            }
        }
        summary
    }

    /// Computes the next occurrence's `(defer_at, due_at)` and preserved `RepeatRule`.
    ///
    /// Preserves existing non-optional behavior when no termination condition stops the series;
    /// for full `OPT-22` support (including `planned_at` advancement and `end_condition` stop
    /// detection), prefer [`Self::compute_next_schedule_with_planned`].
    pub fn compute_next_schedule(
        &self,
        current_defer_at: Option<&FloatingLocalDateTime>,
        current_due_at: Option<&FloatingLocalDateTime>,
        now_local: NaiveDateTime,
    ) -> CoreResult<NextRepeatSchedule> {
        let mut rule = self.normalized()?;

        match rule.anchor {
            RepeatAnchor::FixedSchedule => {
                compute_fixed_schedule(&mut rule, current_defer_at, None, current_due_at, now_local)
            }
            RepeatAnchor::AfterCompletion => compute_after_completion(
                &mut rule,
                current_defer_at,
                None,
                current_due_at,
                now_local,
            ),
        }
    }

    /// Computes the next occurrence's `(defer_at, planned_at, due_at)` and updated `RepeatRule`,
    /// returning `Ok(None)` when `end_condition` terminates the repeat series (`OPT-22`):
    ///
    /// - `RemainingOccurrences(n)`: decrements `n` by 1 and stops (`Ok(None)`) when it reaches `0`.
    /// - `UntilDate(until)`: stops (`Ok(None)`) when the computed next occurrence's anchor date is
    ///   strictly after `until`.
    /// - `catch_up_automatically`: when `true` (default), overdue `FixedSchedule` tasks skip
    ///   elapsed cycles; when `false`, advances strictly by `+1` cycle.
    /// - `planned_at`: synchronously shifted by the same relative offset or repeat step as
    ///   `defer_at` / `due_at`.
    pub fn compute_next_schedule_with_planned(
        &self,
        current_defer_at: Option<&FloatingLocalDateTime>,
        current_planned_at: Option<&FloatingLocalDateTime>,
        current_due_at: Option<&FloatingLocalDateTime>,
        now_local: NaiveDateTime,
    ) -> CoreResult<Option<NextRepeatSchedule>> {
        let mut rule = self.normalized()?;

        if let Some(RepeatEndCondition::RemainingOccurrences(remaining)) = rule.end_condition {
            let next_remaining = remaining.saturating_sub(1);
            if next_remaining == 0 {
                return Ok(None);
            }
            rule.end_condition = Some(RepeatEndCondition::RemainingOccurrences(next_remaining));
        }

        let next = match rule.anchor {
            RepeatAnchor::FixedSchedule => compute_fixed_schedule(
                &mut rule,
                current_defer_at,
                current_planned_at,
                current_due_at,
                now_local,
            )?,
            RepeatAnchor::AfterCompletion => compute_after_completion(
                &mut rule,
                current_defer_at,
                current_planned_at,
                current_due_at,
                now_local,
            )?,
        };

        if let Some(RepeatEndCondition::UntilDate(until_date)) = rule.end_condition {
            let anchor_date = next
                .due_at
                .as_ref()
                .or(next.defer_at.as_ref())
                .or(next.planned_at.as_ref())
                .map(FloatingLocalDateTime::date);
            if anchor_date.is_some_and(|d| d > until_date) {
                return Ok(None);
            }
        }

        Ok(Some(next))
    }
}

fn shift_by_offset(
    anchor_next: &FloatingLocalDateTime,
    anchor_prev: &FloatingLocalDateTime,
    target_prev: &FloatingLocalDateTime,
    context: &str,
) -> CoreResult<FloatingLocalDateTime> {
    let offset = target_prev.to_naive() - anchor_prev.to_naive();
    let shifted_naive = anchor_next
        .to_naive()
        .checked_add_signed(offset)
        .ok_or_else(|| CoreError::Validation(format!("overflow applying {context} offset")))?;
    FloatingLocalDateTime::from_date_and_time(
        shifted_naive.date(),
        shifted_naive.time().hour(),
        shifted_naive.time().minute(),
    )
}

fn advance_fixed_schedule_date(
    base_date: NaiveDate,
    hour: u32,
    minute: u32,
    rule: &RepeatRule,
    anchor_day: u8,
    now_local: NaiveDateTime,
) -> CoreResult<NaiveDate> {
    if rule.catch_up_automatically {
        advance_fixed_until_after(base_date, hour, minute, rule, anchor_day, now_local)
    } else {
        advance_once(base_date, rule, anchor_day)
    }
}

fn compute_fixed_schedule(
    rule: &mut RepeatRule,
    current_defer_at: Option<&FloatingLocalDateTime>,
    current_planned_at: Option<&FloatingLocalDateTime>,
    current_due_at: Option<&FloatingLocalDateTime>,
    now_local: NaiveDateTime,
) -> CoreResult<NextRepeatSchedule> {
    match (current_defer_at, current_due_at) {
        (Some(defer), Some(due)) => {
            let effective_anchor_day = resolve_anchor_day(rule, due.date());
            let next_due_date = advance_fixed_schedule_date(
                due.date(),
                due.time().hour(),
                due.time().minute(),
                rule,
                effective_anchor_day,
                now_local,
            )?;
            let next_due = FloatingLocalDateTime::from_date_and_time(
                next_due_date,
                due.time().hour(),
                due.time().minute(),
            )?;
            let next_defer = shift_by_offset(&next_due, due, defer, "defer/due")?;
            let next_planned = current_planned_at
                .map(|planned| shift_by_offset(&next_due, due, planned, "planned/due"))
                .transpose()?;
            Ok(NextRepeatSchedule {
                defer_at: Some(next_defer),
                planned_at: next_planned,
                due_at: Some(next_due),
                next_rule: rule.clone(),
            })
        }
        (None, Some(due)) => {
            let effective_anchor_day = resolve_anchor_day(rule, due.date());
            let next_due_date = advance_fixed_schedule_date(
                due.date(),
                due.time().hour(),
                due.time().minute(),
                rule,
                effective_anchor_day,
                now_local,
            )?;
            let next_due = FloatingLocalDateTime::from_date_and_time(
                next_due_date,
                due.time().hour(),
                due.time().minute(),
            )?;
            let next_planned = current_planned_at
                .map(|planned| shift_by_offset(&next_due, due, planned, "planned/due"))
                .transpose()?;
            Ok(NextRepeatSchedule {
                defer_at: None,
                planned_at: next_planned,
                due_at: Some(next_due),
                next_rule: rule.clone(),
            })
        }
        (Some(defer), None) => {
            let effective_anchor_day = resolve_anchor_day(rule, defer.date());
            let next_defer_date = advance_fixed_schedule_date(
                defer.date(),
                defer.time().hour(),
                defer.time().minute(),
                rule,
                effective_anchor_day,
                now_local,
            )?;
            let next_defer = FloatingLocalDateTime::from_date_and_time(
                next_defer_date,
                defer.time().hour(),
                defer.time().minute(),
            )?;
            let next_planned = current_planned_at
                .map(|planned| shift_by_offset(&next_defer, defer, planned, "planned/defer"))
                .transpose()?;
            Ok(NextRepeatSchedule {
                defer_at: Some(next_defer),
                planned_at: next_planned,
                due_at: None,
                next_rule: rule.clone(),
            })
        }
        (None, None) => {
            if let Some(planned) = current_planned_at {
                let effective_anchor_day = resolve_anchor_day(rule, planned.date());
                let next_planned_date = advance_fixed_schedule_date(
                    planned.date(),
                    planned.time().hour(),
                    planned.time().minute(),
                    rule,
                    effective_anchor_day,
                    now_local,
                )?;
                let next_planned = FloatingLocalDateTime::from_date_and_time(
                    next_planned_date,
                    planned.time().hour(),
                    planned.time().minute(),
                )?;
                Ok(NextRepeatSchedule {
                    defer_at: None,
                    planned_at: Some(next_planned),
                    due_at: None,
                    next_rule: rule.clone(),
                })
            } else {
                let base_date = now_local.date();
                let effective_anchor_day = resolve_anchor_day(rule, base_date);
                let (hour, minute) = ScheduleKind::Defer.default_time();
                let next_date = advance_once(base_date, rule, effective_anchor_day)?;
                let next_defer =
                    FloatingLocalDateTime::from_date_and_time(next_date, hour, minute)?;
                Ok(NextRepeatSchedule {
                    defer_at: Some(next_defer),
                    planned_at: None,
                    due_at: None,
                    next_rule: rule.clone(),
                })
            }
        }
    }
}

fn compute_after_completion(
    rule: &mut RepeatRule,
    current_defer_at: Option<&FloatingLocalDateTime>,
    current_planned_at: Option<&FloatingLocalDateTime>,
    current_due_at: Option<&FloatingLocalDateTime>,
    now_local: NaiveDateTime,
) -> CoreResult<NextRepeatSchedule> {
    let base_date = now_local.date();
    let effective_anchor_day = rule.anchor_day.unwrap_or(base_date.day() as u8);

    match (current_defer_at, current_due_at) {
        (Some(defer), Some(due)) => {
            let next_defer_date = advance_once(base_date, rule, effective_anchor_day)?;
            let next_defer = FloatingLocalDateTime::from_date_and_time(
                next_defer_date,
                defer.time().hour(),
                defer.time().minute(),
            )?;
            let span = due.to_naive() - defer.to_naive();
            let next_due = if span >= TimeDelta::zero() {
                shift_by_offset(&next_defer, defer, due, "defer-to-due")?
            } else {
                let next_due_date = advance_once(base_date, rule, effective_anchor_day)?;
                FloatingLocalDateTime::from_date_and_time(
                    next_due_date,
                    due.time().hour(),
                    due.time().minute(),
                )?
            };
            let next_planned = current_planned_at
                .map(|planned| {
                    let p_span = planned.to_naive() - defer.to_naive();
                    if p_span >= TimeDelta::zero() {
                        shift_by_offset(&next_defer, defer, planned, "defer-to-planned")
                    } else {
                        let next_p_date = advance_once(base_date, rule, effective_anchor_day)?;
                        FloatingLocalDateTime::from_date_and_time(
                            next_p_date,
                            planned.time().hour(),
                            planned.time().minute(),
                        )
                    }
                })
                .transpose()?;
            Ok(NextRepeatSchedule {
                defer_at: Some(next_defer),
                planned_at: next_planned,
                due_at: Some(next_due),
                next_rule: rule.clone(),
            })
        }
        (None, Some(due)) => {
            let next_due_date = advance_once(base_date, rule, effective_anchor_day)?;
            let next_due = FloatingLocalDateTime::from_date_and_time(
                next_due_date,
                due.time().hour(),
                due.time().minute(),
            )?;
            let next_planned = current_planned_at
                .map(|planned| shift_by_offset(&next_due, due, planned, "planned/due"))
                .transpose()?;
            Ok(NextRepeatSchedule {
                defer_at: None,
                planned_at: next_planned,
                due_at: Some(next_due),
                next_rule: rule.clone(),
            })
        }
        (Some(defer), None) => {
            let next_defer_date = advance_once(base_date, rule, effective_anchor_day)?;
            let next_defer = FloatingLocalDateTime::from_date_and_time(
                next_defer_date,
                defer.time().hour(),
                defer.time().minute(),
            )?;
            let next_planned = current_planned_at
                .map(|planned| shift_by_offset(&next_defer, defer, planned, "planned/defer"))
                .transpose()?;
            Ok(NextRepeatSchedule {
                defer_at: Some(next_defer),
                planned_at: next_planned,
                due_at: None,
                next_rule: rule.clone(),
            })
        }
        (None, None) => {
            if let Some(planned) = current_planned_at {
                let next_planned_date = advance_once(base_date, rule, effective_anchor_day)?;
                let next_planned = FloatingLocalDateTime::from_date_and_time(
                    next_planned_date,
                    planned.time().hour(),
                    planned.time().minute(),
                )?;
                Ok(NextRepeatSchedule {
                    defer_at: None,
                    planned_at: Some(next_planned),
                    due_at: None,
                    next_rule: rule.clone(),
                })
            } else {
                let next_date = advance_once(base_date, rule, effective_anchor_day)?;
                let (hour, minute) = ScheduleKind::Defer.default_time();
                let next_defer =
                    FloatingLocalDateTime::from_date_and_time(next_date, hour, minute)?;
                Ok(NextRepeatSchedule {
                    defer_at: Some(next_defer),
                    planned_at: None,
                    due_at: None,
                    next_rule: rule.clone(),
                })
            }
        }
    }
}

/// Ensures `anchor_day` is captured for `Months` / `Years` rules so month-end dates never drift.
fn resolve_anchor_day(rule: &mut RepeatRule, base_date: NaiveDate) -> u8 {
    match rule.unit {
        RepeatUnit::Months | RepeatUnit::Years => {
            let anchor = rule.anchor_day.unwrap_or(base_date.day() as u8);
            rule.anchor_day = Some(anchor);
            anchor
        }
        RepeatUnit::Days | RepeatUnit::Weeks => rule.anchor_day.unwrap_or(base_date.day() as u8),
    }
}

/// Steps `base_date` forward at least once and skips past all overdue cycles until
/// `(candidate_date, hour, minute) > now_local`.
fn advance_fixed_until_after(
    base_date: NaiveDate,
    hour: u32,
    minute: u32,
    rule: &RepeatRule,
    anchor_day: u8,
    now_local: NaiveDateTime,
) -> CoreResult<NaiveDate> {
    let mut candidate = advance_once(base_date, rule, anchor_day)?;
    let candidate_dt =
        FloatingLocalDateTime::from_date_and_time(candidate, hour, minute)?.to_naive();
    if candidate_dt > now_local {
        return Ok(candidate);
    }

    // Fast-forward large overdue gaps in O(1) before fine-stepping so even multi-decade
    // overdue tasks finish instantaneously without unbounded loops.
    let now_date = now_local.date();
    match rule.unit {
        RepeatUnit::Days => {
            let step = i64::from(rule.interval);
            let gap_days = (now_date - candidate).num_days();
            if gap_days > 0 {
                let jumps = gap_days / step;
                if jumps > 0 {
                    candidate = add_days_checked(candidate, jumps.saturating_mul(step))?;
                }
            }
        }
        RepeatUnit::Weeks => {
            let step_days = i64::from(rule.interval).saturating_mul(7);
            let gap_days = (now_date - candidate).num_days();
            if gap_days >= step_days {
                let jumps = gap_days / step_days;
                if jumps > 0 {
                    candidate = add_days_checked(candidate, jumps.saturating_mul(step_days))?;
                }
            }
        }
        RepeatUnit::Months => {
            let step = i64::from(rule.interval);
            let total_months_cand =
                i64::from(candidate.year()) * 12 + i64::from(candidate.month() - 1);
            let total_months_now =
                i64::from(now_date.year()) * 12 + i64::from(now_date.month() - 1);
            let diff = total_months_now - total_months_cand;
            if diff >= step {
                let jumps = diff / step;
                candidate = add_months_anchored(candidate, jumps.saturating_mul(step), anchor_day)?;
            }
        }
        RepeatUnit::Years => {
            let step = i64::from(rule.interval);
            let diff_years = i64::from(now_date.year() - candidate.year());
            if diff_years >= step {
                let jumps = diff_years / step;
                let total_months = jumps.saturating_mul(step).saturating_mul(12);
                candidate = add_months_anchored(candidate, total_months, anchor_day)?;
            }
        }
    }

    // Fine-step at most a handful of iterations to cross the exact `now_local` boundary.
    loop {
        let dt = FloatingLocalDateTime::from_date_and_time(candidate, hour, minute)?.to_naive();
        if dt > now_local {
            return Ok(candidate);
        }
        candidate = advance_once(candidate, rule, anchor_day)?;
    }
}

/// Advances `date` by exactly one cycle of `rule`.
fn advance_once(date: NaiveDate, rule: &RepeatRule, anchor_day: u8) -> CoreResult<NaiveDate> {
    match rule.unit {
        RepeatUnit::Days => add_days_checked(date, i64::from(rule.interval)),
        RepeatUnit::Weeks => {
            if rule.weekdays.is_empty() {
                add_days_checked(date, i64::from(rule.interval).saturating_mul(7))
            } else {
                match rule.anchor {
                    RepeatAnchor::FixedSchedule => {
                        advance_weekly_with_weekdays(date, rule.interval, &rule.weekdays)
                    }
                    RepeatAnchor::AfterCompletion => advance_weekly_after_completion_with_weekdays(
                        date,
                        rule.interval,
                        &rule.weekdays,
                    ),
                }
            }
        }
        RepeatUnit::Months => add_months_anchored(date, i64::from(rule.interval), anchor_day),
        RepeatUnit::Years => {
            let months = i64::from(rule.interval).saturating_mul(12);
            add_months_anchored(date, months, anchor_day)
        }
    }
}

fn advance_weekly_with_weekdays(
    date: NaiveDate,
    interval_weeks: u32,
    sorted_weekdays: &[RepeatWeekday],
) -> CoreResult<NaiveDate> {
    let current_wd = RepeatWeekday::from_chrono(date.weekday());
    let current_offset = current_wd.num_days_from_monday();

    // First look for a later selected weekday within the same ISO week (Mon..Sun).
    if let Some(next_wd) = sorted_weekdays.iter().copied().find(|&wd| wd > current_wd) {
        let delta = next_wd.num_days_from_monday() - current_offset;
        return add_days_checked(date, delta);
    }

    // Otherwise jump `interval_weeks` weeks forward from Monday of `date`'s week
    // and select the earliest weekday in `sorted_weekdays`.
    let week_monday = add_days_checked(date, -current_offset)?;
    let target_monday = add_days_checked(week_monday, i64::from(interval_weeks).saturating_mul(7))?;
    let first_wd = sorted_weekdays[0];
    add_days_checked(target_monday, first_wd.num_days_from_monday())
}

/// For `RepeatAnchor::AfterCompletion` weekly rules with explicit `weekdays`, always advance
/// the full `interval_weeks` weeks from the completion date first, then snap forward to the
/// earliest matching weekday on or after `target_floor`.
fn advance_weekly_after_completion_with_weekdays(
    date: NaiveDate,
    interval_weeks: u32,
    sorted_weekdays: &[RepeatWeekday],
) -> CoreResult<NaiveDate> {
    let target_floor = add_days_checked(date, i64::from(interval_weeks).saturating_mul(7))?;
    let floor_wd = RepeatWeekday::from_chrono(target_floor.weekday());
    let floor_offset = floor_wd.num_days_from_monday();

    if let Some(match_wd) = sorted_weekdays.iter().copied().find(|&wd| wd >= floor_wd) {
        let delta = match_wd.num_days_from_monday() - floor_offset;
        return add_days_checked(target_floor, delta);
    }

    let next_week_monday = add_days_checked(target_floor, 7 - floor_offset)?;
    let first_wd = sorted_weekdays[0];
    add_days_checked(next_week_monday, first_wd.num_days_from_monday())
}

fn add_days_checked(date: NaiveDate, days: i64) -> CoreResult<NaiveDate> {
    let delta = TimeDelta::try_days(days)
        .ok_or_else(|| CoreError::Validation(format!("repeat day offset out of range: {days}")))?;
    date.checked_add_signed(delta).ok_or_else(|| {
        CoreError::Validation(format!("date overflow applying {days} days to {date}"))
    })
}

/// Adds `months` calendar months to `date`, clamping day-of-month to `min(anchor_day, days_in_target_month)`.
fn add_months_anchored(date: NaiveDate, months: i64, anchor_day: u8) -> CoreResult<NaiveDate> {
    let zero_based_month = i64::from(date.year()) * 12 + i64::from(date.month() - 1);
    let target_total = zero_based_month
        .checked_add(months)
        .ok_or_else(|| CoreError::Validation("repeat month calculation overflow".to_string()))?;
    let target_year = i32::try_from(target_total.div_euclid(12))
        .map_err(|_| CoreError::Validation("repeat target year out of range".to_string()))?;
    let target_month = (target_total.rem_euclid(12) + 1) as u32;
    let max_day = days_in_month(target_year, target_month)?;
    let clamped_day = u32::from(anchor_day).min(max_day);
    NaiveDate::from_ymd_opt(target_year, target_month, clamped_day).ok_or_else(|| {
        CoreError::Validation(format!(
            "invalid repeat target date {target_year:04}-{target_month:02}-{clamped_day:02}"
        ))
    })
}

fn days_in_month(year: i32, month: u32) -> CoreResult<u32> {
    let (next_year, next_month) = if month == 12 {
        (
            year.checked_add(1)
                .ok_or_else(|| CoreError::Validation("year overflow".to_string()))?,
            1,
        )
    } else {
        (year, month + 1)
    };
    let first_of_month = NaiveDate::from_ymd_opt(year, month, 1)
        .ok_or_else(|| CoreError::Validation(format!("invalid year/month {year}-{month}")))?;
    let first_of_next = NaiveDate::from_ymd_opt(next_year, next_month, 1).ok_or_else(|| {
        CoreError::Validation(format!("invalid next year/month {next_year}-{next_month}"))
    })?;
    Ok((first_of_next - first_of_month).num_days() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::time::{normalize_defer_at, normalize_due_at};

    fn dt(y: i32, m: u32, d: u32, h: u32, min: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(h, min, 0)
            .unwrap()
    }

    #[test]
    fn repeat_rule_validates_normalizes_and_formats_chinese_summaries() {
        assert!(matches!(
            RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Days, 0),
            Err(CoreError::Validation(_))
        ));
        assert!(matches!(
            RepeatRule {
                anchor: RepeatAnchor::FixedSchedule,
                unit: RepeatUnit::Days,
                interval: 1,
                weekdays: vec![RepeatWeekday::Mon],
                anchor_day: None,
                ..RepeatRule::default()
            }
            .normalized(),
            Err(CoreError::Validation(_))
        ));
        assert!(matches!(
            RepeatRule {
                anchor: RepeatAnchor::FixedSchedule,
                unit: RepeatUnit::Months,
                interval: 1,
                weekdays: vec![],
                anchor_day: Some(32),
                ..RepeatRule::default()
            }
            .normalized(),
            Err(CoreError::Validation(_))
        ));

        let weekly = RepeatRule::weekly_on(
            RepeatAnchor::FixedSchedule,
            1,
            [RepeatWeekday::Thu, RepeatWeekday::Mon, RepeatWeekday::Thu],
        )
        .unwrap();
        assert_eq!(
            weekly.weekdays,
            vec![RepeatWeekday::Mon, RepeatWeekday::Thu]
        );
        assert_eq!(weekly.summary_zh(), "每 1 周（周一、周四）· 固定周期");

        let after = RepeatRule::new(RepeatAnchor::AfterCompletion, RepeatUnit::Days, 3).unwrap();
        assert_eq!(after.summary_zh(), "完成后每 3 天");

        let json = weekly.to_json_string().unwrap();
        let parsed = RepeatRule::from_json_str(&json).unwrap();
        assert_eq!(parsed, weekly);
    }

    #[test]
    fn fixed_schedule_daily_skips_overdue_storm_and_preserves_defer_offset() {
        let rule = RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Days, 1).unwrap();
        let defer = normalize_defer_at("2026-12-01T08:00").unwrap();
        let due = normalize_due_at("2026-12-01T18:00").unwrap();

        // Task was overdue for 10 days (completed on Dec 11 at 19:00):
        // must jump cleanly to Dec 12 (strictly > now_local), NOT Dec 2!
        let next = rule
            .compute_next_schedule(Some(&defer), Some(&due), dt(2026, 12, 11, 19, 0))
            .unwrap();
        assert_eq!(next.due_at.as_ref().unwrap().as_str(), "2026-12-12T18:00");
        assert_eq!(next.defer_at.as_ref().unwrap().as_str(), "2026-12-12T08:00");

        // Completed early on Dec 1 at 12:00 (before due 18:00): advances by 1 day to Dec 2.
        let early = rule
            .compute_next_schedule(Some(&defer), Some(&due), dt(2026, 12, 1, 12, 0))
            .unwrap();
        assert_eq!(early.due_at.as_ref().unwrap().as_str(), "2026-12-02T18:00");
        assert_eq!(
            early.defer_at.as_ref().unwrap().as_str(),
            "2026-12-02T08:00"
        );
    }

    #[test]
    fn fixed_schedule_weekly_weekdays_advances_across_selected_days_and_intervals() {
        // Every 2 weeks on Mon & Thu.
        let rule = RepeatRule::weekly_on(
            RepeatAnchor::FixedSchedule,
            2,
            [RepeatWeekday::Mon, RepeatWeekday::Thu],
        )
        .unwrap();

        // Mon 2026-12-07 -> Thu 2026-12-10 (same week)
        let d1 = normalize_due_at("2026-12-07T23:59").unwrap();
        let n1 = rule
            .compute_next_schedule(None, Some(&d1), dt(2026, 12, 7, 10, 0))
            .unwrap();
        assert_eq!(n1.due_at.as_ref().unwrap().as_str(), "2026-12-10T23:59");

        // Thu 2026-12-10 -> jumps 2 weeks to Mon 2026-12-21
        let n2 = rule
            .compute_next_schedule(None, n1.due_at.as_ref(), dt(2026, 12, 10, 10, 0))
            .unwrap();
        assert_eq!(n2.due_at.as_ref().unwrap().as_str(), "2026-12-21T23:59");
    }

    #[test]
    fn fixed_schedule_monthly_and_yearly_prevent_month_end_and_leap_day_drift() {
        // Monthly on the 31st across common year Feb (28) and back to Mar (31).
        let rule = RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Months, 1).unwrap();
        let jan31 = normalize_due_at("2026-01-31T23:59").unwrap();

        let feb = rule
            .compute_next_schedule(None, Some(&jan31), dt(2026, 1, 31, 12, 0))
            .unwrap();
        assert_eq!(feb.due_at.as_ref().unwrap().as_str(), "2026-02-28T23:59");
        assert_eq!(feb.next_rule.anchor_day, Some(31));

        let mar = feb
            .next_rule
            .compute_next_schedule(None, feb.due_at.as_ref(), dt(2026, 2, 28, 12, 0))
            .unwrap();
        assert_eq!(mar.due_at.as_ref().unwrap().as_str(), "2026-03-31T23:59");
        assert_eq!(mar.next_rule.anchor_day, Some(31));

        // Leap year Jan 31 -> Feb 29 -> Mar 31.
        let jan31_leap = normalize_due_at("2028-01-31T23:59").unwrap();
        let feb_leap = rule
            .compute_next_schedule(None, Some(&jan31_leap), dt(2028, 1, 31, 12, 0))
            .unwrap();
        assert_eq!(
            feb_leap.due_at.as_ref().unwrap().as_str(),
            "2028-02-29T23:59"
        );
        let mar_leap = feb_leap
            .next_rule
            .compute_next_schedule(None, feb_leap.due_at.as_ref(), dt(2028, 2, 29, 12, 0))
            .unwrap();
        assert_eq!(
            mar_leap.due_at.as_ref().unwrap().as_str(),
            "2028-03-31T23:59"
        );

        // Yearly leap day: 2028-02-29 -> 2029-02-28 -> ... -> 2032-02-29!
        let yearly = RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Years, 1).unwrap();
        let leap_day = normalize_due_at("2028-02-29T23:59").unwrap();
        let y2029 = yearly
            .compute_next_schedule(None, Some(&leap_day), dt(2028, 2, 29, 10, 0))
            .unwrap();
        assert_eq!(y2029.due_at.as_ref().unwrap().as_str(), "2029-02-28T23:59");
        assert_eq!(y2029.next_rule.anchor_day, Some(29));
        // Overdue jump straight to 2032 returns Feb 29!
        let y2032 = y2029
            .next_rule
            .compute_next_schedule(None, y2029.due_at.as_ref(), dt(2031, 6, 1, 10, 0))
            .unwrap();
        assert_eq!(y2032.due_at.as_ref().unwrap().as_str(), "2032-02-29T23:59");
    }

    #[test]
    fn after_completion_advances_from_completion_date_and_preserves_span() {
        let rule = RepeatRule::new(RepeatAnchor::AfterCompletion, RepeatUnit::Days, 3).unwrap();
        let defer = normalize_defer_at("2026-12-01T09:00").unwrap();
        let due = normalize_due_at("2026-12-03T18:00").unwrap();

        // Completed on Dec 10: defer -> Dec 13 09:00, due -> Dec 15 18:00 (2d9h span preserved).
        let next = rule
            .compute_next_schedule(Some(&defer), Some(&due), dt(2026, 12, 10, 14, 30))
            .unwrap();
        assert_eq!(next.defer_at.as_ref().unwrap().as_str(), "2026-12-13T09:00");
        assert_eq!(next.due_at.as_ref().unwrap().as_str(), "2026-12-15T18:00");

        // No dates at all -> sets defer_at 3 days from completion at 00:00.
        let no_dates = rule
            .compute_next_schedule(None, None, dt(2026, 12, 10, 14, 30))
            .unwrap();
        assert_eq!(
            no_dates.defer_at.as_ref().unwrap().as_str(),
            "2026-12-13T00:00"
        );
        assert_eq!(no_dates.due_at, None);
    }

    #[test]
    fn opt22_remaining_occurrences_decrements_and_stops_at_zero() {
        let rule = RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Days, 1)
            .unwrap()
            .with_end_condition(Some(RepeatEndCondition::RemainingOccurrences(3)));
        let due1 = normalize_due_at("2026-12-08T18:00").unwrap();

        let next1 = rule
            .compute_next_schedule_with_planned(None, None, Some(&due1), dt(2026, 12, 8, 12, 0))
            .unwrap()
            .expect("3 -> 2 must spawn 2nd occurrence");
        assert_eq!(next1.due_at.as_ref().unwrap().as_str(), "2026-12-09T18:00");
        assert_eq!(
            next1.next_rule.end_condition,
            Some(RepeatEndCondition::RemainingOccurrences(2))
        );

        let next2 = next1
            .next_rule
            .compute_next_schedule_with_planned(
                None,
                None,
                next1.due_at.as_ref(),
                dt(2026, 12, 9, 12, 0),
            )
            .unwrap()
            .expect("2 -> 1 must spawn 3rd occurrence");
        assert_eq!(next2.due_at.as_ref().unwrap().as_str(), "2026-12-10T18:00");
        assert_eq!(
            next2.next_rule.end_condition,
            Some(RepeatEndCondition::RemainingOccurrences(1))
        );

        let next3 = next2
            .next_rule
            .compute_next_schedule_with_planned(
                None,
                None,
                next2.due_at.as_ref(),
                dt(2026, 12, 10, 12, 0),
            )
            .unwrap();
        assert!(
            next3.is_none(),
            "1 -> 0 must stop spawning any further successor"
        );
    }

    #[test]
    fn opt22_until_date_stops_when_next_anchor_exceeds_deadline() {
        let until = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
        let rule = RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Days, 2)
            .unwrap()
            .with_end_condition(Some(RepeatEndCondition::UntilDate(until)));

        let due1 = normalize_due_at("2026-12-08T18:00").unwrap();
        let next1 = rule
            .compute_next_schedule_with_planned(None, None, Some(&due1), dt(2026, 12, 8, 10, 0))
            .unwrap()
            .expect("Dec 10 <= UntilDate Dec 10 must spawn");
        assert_eq!(next1.due_at.as_ref().unwrap().as_str(), "2026-12-10T18:00");
        assert_eq!(
            next1.next_rule.end_condition,
            Some(RepeatEndCondition::UntilDate(until))
        );

        let next2 = next1
            .next_rule
            .compute_next_schedule_with_planned(
                None,
                None,
                next1.due_at.as_ref(),
                dt(2026, 12, 10, 10, 0),
            )
            .unwrap();
        assert!(
            next2.is_none(),
            "Dec 12 > UntilDate Dec 10 must stop spawning"
        );
    }

    #[test]
    fn opt22_catch_up_false_steps_single_cycle_vs_true_anti_storm() {
        let due = normalize_due_at("2026-12-01T18:00").unwrap();
        let now_overdue = dt(2026, 12, 11, 19, 0);

        let catch_up_on = RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Days, 1)
            .unwrap()
            .with_catch_up_automatically(true);
        let jumped = catch_up_on
            .compute_next_schedule_with_planned(None, None, Some(&due), now_overdue)
            .unwrap()
            .unwrap();
        assert_eq!(jumped.due_at.as_ref().unwrap().as_str(), "2026-12-12T18:00");

        let catch_up_off = RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Days, 1)
            .unwrap()
            .with_catch_up_automatically(false);
        let stepped = catch_up_off
            .compute_next_schedule_with_planned(None, None, Some(&due), now_overdue)
            .unwrap()
            .unwrap();
        assert_eq!(
            stepped.due_at.as_ref().unwrap().as_str(),
            "2026-12-02T18:00",
            "catch_up_automatically=false must advance by +1 period without skipping overdue history"
        );
        assert!(!stepped.next_rule.catch_up_automatically);
    }

    #[test]
    fn opt22_planned_at_advances_synchronously_fixed_and_after_completion() {
        let defer = normalize_defer_at("2026-12-01T09:00").unwrap();
        let planned = normalize_defer_at("2026-12-02T10:30").unwrap();
        let due = normalize_due_at("2026-12-03T18:00").unwrap();

        let fixed = RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Weeks, 1).unwrap();
        let next_fixed = fixed
            .compute_next_schedule_with_planned(
                Some(&defer),
                Some(&planned),
                Some(&due),
                dt(2026, 12, 3, 12, 0),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            next_fixed.defer_at.as_ref().unwrap().as_str(),
            "2026-12-08T09:00"
        );
        assert_eq!(
            next_fixed.planned_at.as_ref().unwrap().as_str(),
            "2026-12-09T10:30"
        );
        assert_eq!(
            next_fixed.due_at.as_ref().unwrap().as_str(),
            "2026-12-10T18:00"
        );

        let after = RepeatRule::new(RepeatAnchor::AfterCompletion, RepeatUnit::Days, 5).unwrap();
        let next_after = after
            .compute_next_schedule_with_planned(
                Some(&defer),
                Some(&planned),
                Some(&due),
                dt(2026, 12, 10, 15, 0),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            next_after.defer_at.as_ref().unwrap().as_str(),
            "2026-12-15T09:00"
        );
        assert_eq!(
            next_after.planned_at.as_ref().unwrap().as_str(),
            "2026-12-16T10:30"
        );
        assert_eq!(
            next_after.due_at.as_ref().unwrap().as_str(),
            "2026-12-17T18:00"
        );

        // Planned-only task (no defer, no due) advances planned_at directly.
        let planned_only = fixed
            .compute_next_schedule_with_planned(None, Some(&planned), None, dt(2026, 12, 2, 9, 0))
            .unwrap()
            .unwrap();
        assert_eq!(planned_only.defer_at, None);
        assert_eq!(planned_only.due_at, None);
        assert_eq!(
            planned_only.planned_at.as_ref().unwrap().as_str(),
            "2026-12-09T10:30"
        );
    }

    #[test]
    fn opt22_legacy_repeat_rule_json_and_rrule_backwards_compatible() {
        let legacy_json =
            r#"{"anchor":"fixed_schedule","unit":"weeks","interval":2,"weekdays":["mon","thu"]}"#;
        let parsed = RepeatRule::from_json_str(legacy_json).expect("legacy JSON must deserialize");
        assert_eq!(parsed.end_condition, None);
        assert!(parsed.catch_up_automatically);

        let rrule =
            RepeatRule::from_rrule_str("RRULE:FREQ=DAILY;INTERVAL=1;COUNT=4;FOVEA_CATCH_UP=FALSE")
                .expect("RRULE with COUNT and FOVEA_CATCH_UP must parse");
        assert_eq!(
            rrule.end_condition,
            Some(RepeatEndCondition::RemainingOccurrences(4))
        );
        assert!(!rrule.catch_up_automatically);

        let rrule_until =
            RepeatRule::from_rrule_str("FREQ=WEEKLY;UNTIL=20261231").expect("UNTIL must parse");
        assert_eq!(
            rrule_until.end_condition,
            Some(RepeatEndCondition::UntilDate(
                NaiveDate::from_ymd_opt(2026, 12, 31).unwrap()
            ))
        );
    }
}
