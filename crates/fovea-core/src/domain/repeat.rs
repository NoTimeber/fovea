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
}

/// Computed schedule dates and preserved rule for the newly spawned next occurrence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextRepeatSchedule {
    pub defer_at: Option<FloatingLocalDateTime>,
    pub due_at: Option<FloatingLocalDateTime>,
    /// Normalized rule to persist on the next occurrence (preserving `anchor_day`).
    pub next_rule: RepeatRule,
}

impl RepeatRule {
    /// Creates a new repeat rule without weekday constraints or explicit day anchor.
    pub fn new(anchor: RepeatAnchor, unit: RepeatUnit, interval: u32) -> CoreResult<Self> {
        Self {
            anchor,
            unit,
            interval,
            weekdays: Vec::new(),
            anchor_day: None,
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
        }
        .normalized()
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

        match self.anchor {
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
        }
    }

    /// Computes the next occurrence's `(defer_at, due_at)` and preserved `RepeatRule`.
    ///
    /// - **`FixedSchedule` (`F-42`)**:
    ///   - Anchors on `due_at` if present (preserving the exact `defer_at - due_at` offset when
    ///     both are set), else on `defer_at`, else on `now_local.date()` (emitted as `defer_at` at `00:00`).
    ///   - Steps forward by at least one cycle and skips past any already-elapsed overdue periods
    ///     until the anchor timestamp is strictly greater than `now_local`, preventing overdue storms.
    /// - **`AfterCompletion` (`F-43`)**:
    ///   - Steps forward once from `now_local.date()` preserving the original wall-clock `HH:MM`.
    ///   - When both `defer_at` and `due_at` are set, advances `defer_at` from `now_local.date()`
    ///     and preserves the lead-time span `due_at - defer_at` (when `due_at >= defer_at`), or
    ///     advances `due_at` independently if `due_at < defer_at`.
    pub fn compute_next_schedule(
        &self,
        current_defer_at: Option<&FloatingLocalDateTime>,
        current_due_at: Option<&FloatingLocalDateTime>,
        now_local: NaiveDateTime,
    ) -> CoreResult<NextRepeatSchedule> {
        let mut rule = self.normalized()?;

        match rule.anchor {
            RepeatAnchor::FixedSchedule => {
                compute_fixed_schedule(&mut rule, current_defer_at, current_due_at, now_local)
            }
            RepeatAnchor::AfterCompletion => {
                compute_after_completion(&mut rule, current_defer_at, current_due_at, now_local)
            }
        }
    }
}

fn compute_fixed_schedule(
    rule: &mut RepeatRule,
    current_defer_at: Option<&FloatingLocalDateTime>,
    current_due_at: Option<&FloatingLocalDateTime>,
    now_local: NaiveDateTime,
) -> CoreResult<NextRepeatSchedule> {
    match (current_defer_at, current_due_at) {
        (Some(defer), Some(due)) => {
            let effective_anchor_day = resolve_anchor_day(rule, due.date());
            let next_due_date = advance_fixed_until_after(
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
            let offset = defer.to_naive() - due.to_naive();
            let next_defer_naive =
                next_due
                    .to_naive()
                    .checked_add_signed(offset)
                    .ok_or_else(|| {
                        CoreError::Validation(
                            "overflow applying defer/due offset for next repeat".into(),
                        )
                    })?;
            let next_defer = FloatingLocalDateTime::from_date_and_time(
                next_defer_naive.date(),
                next_defer_naive.time().hour(),
                next_defer_naive.time().minute(),
            )?;
            Ok(NextRepeatSchedule {
                defer_at: Some(next_defer),
                due_at: Some(next_due),
                next_rule: rule.clone(),
            })
        }
        (None, Some(due)) => {
            let effective_anchor_day = resolve_anchor_day(rule, due.date());
            let next_due_date = advance_fixed_until_after(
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
            Ok(NextRepeatSchedule {
                defer_at: None,
                due_at: Some(next_due),
                next_rule: rule.clone(),
            })
        }
        (Some(defer), None) => {
            let effective_anchor_day = resolve_anchor_day(rule, defer.date());
            let next_defer_date = advance_fixed_until_after(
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
            Ok(NextRepeatSchedule {
                defer_at: Some(next_defer),
                due_at: None,
                next_rule: rule.clone(),
            })
        }
        (None, None) => {
            let base_date = now_local.date();
            let effective_anchor_day = resolve_anchor_day(rule, base_date);
            let (hour, minute) = ScheduleKind::Defer.default_time();
            let next_date = advance_once(base_date, rule, effective_anchor_day)?;
            let next_defer = FloatingLocalDateTime::from_date_and_time(next_date, hour, minute)?;
            Ok(NextRepeatSchedule {
                defer_at: Some(next_defer),
                due_at: None,
                next_rule: rule.clone(),
            })
        }
    }
}

fn compute_after_completion(
    rule: &mut RepeatRule,
    current_defer_at: Option<&FloatingLocalDateTime>,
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
                let next_due_naive =
                    next_defer
                        .to_naive()
                        .checked_add_signed(span)
                        .ok_or_else(|| {
                            CoreError::Validation(
                                "overflow applying defer-to-due span for after-completion repeat"
                                    .into(),
                            )
                        })?;
                FloatingLocalDateTime::from_date_and_time(
                    next_due_naive.date(),
                    next_due_naive.time().hour(),
                    next_due_naive.time().minute(),
                )?
            } else {
                let next_due_date = advance_once(base_date, rule, effective_anchor_day)?;
                FloatingLocalDateTime::from_date_and_time(
                    next_due_date,
                    due.time().hour(),
                    due.time().minute(),
                )?
            };
            Ok(NextRepeatSchedule {
                defer_at: Some(next_defer),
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
            Ok(NextRepeatSchedule {
                defer_at: None,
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
            Ok(NextRepeatSchedule {
                defer_at: Some(next_defer),
                due_at: None,
                next_rule: rule.clone(),
            })
        }
        (None, None) => {
            let next_date = advance_once(base_date, rule, effective_anchor_day)?;
            let (hour, minute) = ScheduleKind::Defer.default_time();
            let next_defer = FloatingLocalDateTime::from_date_and_time(next_date, hour, minute)?;
            Ok(NextRepeatSchedule {
                defer_at: Some(next_defer),
                due_at: None,
                next_rule: rule.clone(),
            })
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
        let d1 = normalize_due_at("2026-12-07").unwrap();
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
        let jan31 = normalize_due_at("2026-01-31").unwrap();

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
        let jan31_leap = normalize_due_at("2028-01-31").unwrap();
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
        let leap_day = normalize_due_at("2028-02-29").unwrap();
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
}
