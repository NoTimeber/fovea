//! Forecast view query engine (`F-51`, `OPT-15`).
//!
//! Single-pass batch evaluation grouping scheduled tasks into:
//! - `past_overdue`: non-closed tasks whose `effective_due_at < now_local`
//! - `days`: consecutive calendar buckets `[today, today + horizon_days)` with
//!   explicit `due_count`, `deferred_count`, and coalesced dual-date items (`DeferredAndDue`)
//! - `future`: scheduled items falling on or after `today + horizon_days`
//! - `today_focus_items` (`OPT-15`): deduplicated non-closed, non-on-hold tasks matched by the
//!   configured Forecast Tag (`settings.forecast_tag_id`) and/or effective flag
//!   (`settings.forecast_show_flagged`) for Today's coordination sub-list.

use std::collections::HashSet;

use chrono::{Datelike, NaiveDate, NaiveDateTime, TimeDelta};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::{
    BlockReason, ForecastDayBucket, ForecastEntryKind, ForecastItem, ForecastView, ProjectStatus,
    TagStatus, TaskItemView, TaskViewFilter,
};
use crate::error::CoreResult;
use crate::storage::Storage;
use crate::storage::tasks::evaluate_all_active_workspace_tasks;

/// Setting key storing the selected Forecast Tag UUID (`settings.key`, `OPT-15`).
///
/// Stores a single tag UUID string or empty string when unset.
pub const SETTING_FORECAST_TAG_ID: &str = "forecast_tag_id";

/// Setting key storing whether effectively flagged tasks are surfaced in Today's Forecast focus
/// sub-list (`settings.key`, `OPT-15`; defaults to `"false"`).
pub const SETTING_FORECAST_SHOW_FLAGGED: &str = "forecast_show_flagged";

/// Setting key storing whether tasks with an effective planned date (`effective_planned_at`) are
/// surfaced in their corresponding Forecast calendar buckets (`settings.key`, `OPT-17`; defaults
/// to `"true"` to match OmniFocus 4.7+).
pub const SETTING_FORECAST_SHOW_PLANNED: &str = "forecast_show_planned";

const fn default_true() -> bool {
    true
}

/// Optional Forecast coordination filters for surfacing flexible & planned tasks (`OPT-15`, `OPT-17`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForecastQueryOptions {
    /// Optional Forecast Tag UUID whose active incomplete tasks are surfaced under Today.
    pub forecast_tag_id: Option<Uuid>,
    /// Whether effectively flagged incomplete tasks are surfaced under Today.
    pub include_flagged: bool,
    /// Whether tasks with `effective_planned_at` are bucketed into Forecast (`OPT-17`, default `true`).
    #[serde(default = "default_true")]
    pub include_planned: bool,
}

impl Default for ForecastQueryOptions {
    fn default() -> Self {
        Self {
            forecast_tag_id: None,
            include_flagged: false,
            include_planned: true,
        }
    }
}

/// Classification of why a flexible task was surfaced in [`ForecastSnapshot::today_focus_items`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForecastFocusReason {
    /// Matched via the configured Forecast Tag only.
    ForecastTag,
    /// Matched via effective flag (direct or inherited) only.
    Flagged,
    /// Matched both the configured Forecast Tag and effective flag.
    ForecastTagAndFlagged,
}

impl ForecastFocusReason {
    /// Returns `true` when this focus item matched the configured Forecast Tag.
    pub const fn has_forecast_tag(self) -> bool {
        matches!(self, Self::ForecastTag | Self::ForecastTagAndFlagged)
    }

    /// Returns `true` when this focus item matched the Flagged inclusion option.
    pub const fn is_flagged_match(self) -> bool {
        matches!(self, Self::Flagged | Self::ForecastTagAndFlagged)
    }
}

/// Single flexible task surfaced in Today's coordination sub-list (`OPT-15`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForecastFocusItem {
    pub task: TaskItemView,
    pub reason: ForecastFocusReason,
}

/// Enhanced Forecast view snapshot combining chronological schedule buckets with Today's
/// deduplicated Forecast Tag / Flagged coordination list (`OPT-15`, `OPT-17`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForecastSnapshot {
    /// Standard chronological Forecast buckets (`past_overdue`, `past_planned`, `days`, `future`, `future_planned`).
    pub view: ForecastView,
    /// Configured Forecast Tag UUID applied to this snapshot (if any).
    pub forecast_tag_id: Option<Uuid>,
    /// Whether effectively flagged tasks were included in `today_focus_items`.
    pub include_flagged: bool,
    /// Whether tasks with `effective_planned_at` were bucketed into Forecast (`OPT-17`).
    #[serde(default = "default_true")]
    pub include_planned: bool,
    /// Deduplicated incomplete, non-on-hold tasks matched by `forecast_tag_id` and/or
    /// `include_flagged` that are not already present in `past_overdue`, `past_planned`, or
    /// Today's regular/planned bucket.
    pub today_focus_items: Vec<ForecastFocusItem>,
}

/// Fixed cell count (7 columns Mon..Sun × 6 rows) rendered by the Forecast mini month calendar (`OPT-26`).
pub const MINI_CALENDAR_GRID_DAYS: usize = 42;

/// Computes the inclusive `(grid_start, grid_end)` calendar dates for a standard 6-row × 7-column
/// Monday-first mini month calendar covering `(year, month)` plus its leading/trailing adjacent days
/// (`OPT-26`).
pub fn mini_calendar_grid_range(year: i32, month: u32) -> (NaiveDate, NaiveDate) {
    let clamped_month = month.clamp(1, 12);
    let first_of_month = NaiveDate::from_ymd_opt(year, clamped_month, 1)
        .unwrap_or_else(|| NaiveDate::from_ymd_opt(2026, 1, 1).expect("valid fallback date"));
    let leading_days = i64::from(first_of_month.weekday().num_days_from_monday());
    let grid_start = first_of_month
        .checked_sub_signed(TimeDelta::days(leading_days))
        .unwrap_or(first_of_month);
    let grid_end = grid_start
        .checked_add_signed(TimeDelta::days((MINI_CALENDAR_GRID_DAYS as i64) - 1))
        .unwrap_or(grid_start);
    (grid_start, grid_end)
}

/// Returns all 42 consecutive [`NaiveDate`] cells (Mon..Sun × 6 rows) for `(year, month)` (`OPT-26`).
pub fn mini_calendar_grid_dates(year: i32, month: u32) -> Vec<NaiveDate> {
    let (grid_start, _) = mini_calendar_grid_range(year, month);
    (0..MINI_CALENDAR_GRID_DAYS)
        .filter_map(|offset| grid_start.checked_add_signed(TimeDelta::days(offset as i64)))
        .collect()
}

/// Per-day Forecast schedule distribution counts for a single calendar cell (`OPT-26`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForecastCalendarDayCount {
    /// Calendar date represented by this cell.
    pub date: NaiveDate,
    /// Number of incomplete tasks whose `effective_due_at` lands on `date` and is already overdue.
    pub overdue_count: usize,
    /// Number of non-overdue tasks whose `effective_due_at` lands on `date`.
    pub due_count: usize,
    /// Number of tasks whose `effective_planned_at` lands on `date` (when `include_planned` is true).
    pub planned_count: usize,
    /// Number of tasks whose `effective_defer_at` becomes available on `date` (`date >= today`).
    pub deferred_count: usize,
}

impl ForecastCalendarDayCount {
    /// Returns `true` when this date has at least one overdue or due task.
    pub const fn has_due_or_overdue(&self) -> bool {
        self.overdue_count > 0 || self.due_count > 0
    }

    /// Returns the total visible count for this day given `show_deferred` and `show_planned`.
    pub const fn visible_count(&self, show_deferred: bool, show_planned: bool) -> usize {
        self.overdue_count
            + self.due_count
            + if show_planned { self.planned_count } else { 0 }
            + if show_deferred {
                self.deferred_count
            } else {
                0
            }
    }

    /// Returns `true` if any visible marker dot should be drawn on this calendar cell.
    pub const fn has_any(&self, show_deferred: bool, show_planned: bool) -> bool {
        self.visible_count(show_deferred, show_planned) > 0
    }
}

/// Lightweight single-pass monthly calendar task distribution summary for the Forecast mini month
/// calendar sidebar (`OPT-26`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForecastMonthDayCounts {
    /// Calendar year of the primary displayed month.
    pub year: i32,
    /// Calendar month (`1..=12`) of the primary displayed month.
    pub month: u32,
    /// First calendar date (Monday) of the 6×7 mini-calendar grid (inclusive).
    pub grid_start: NaiveDate,
    /// Last calendar date (Sunday) of the 6×7 mini-calendar grid (inclusive).
    pub grid_end: NaiveDate,
    /// Chronological per-day counts for every date in `[grid_start..=grid_end]` (length 42).
    pub days: Vec<ForecastCalendarDayCount>,
    /// Workspace-wide overdue task count (for the sidebar `过去 / 逾期` shortcut badge).
    pub total_overdue_count: usize,
    /// Workspace-wide past-planned task count (when `include_planned` is enabled).
    pub total_past_planned_count: usize,
    /// Non-overdue due count on `today`.
    pub today_due_count: usize,
    /// Planned count on `today`.
    pub today_planned_count: usize,
    /// Deferred-available count on `today`.
    pub today_deferred_count: usize,
    /// Count of distinct scheduled tasks with dates strictly after `today`.
    pub total_future_count: usize,
}

impl ForecastMonthDayCounts {
    /// Creates a zero-filled [`ForecastMonthDayCounts`] for `(year, month)`.
    pub fn empty_for_month(year: i32, month: u32) -> Self {
        let clamped_month = month.clamp(1, 12);
        let (grid_start, grid_end) = mini_calendar_grid_range(year, clamped_month);
        let days = mini_calendar_grid_dates(year, clamped_month)
            .into_iter()
            .map(|date| ForecastCalendarDayCount {
                date,
                ..ForecastCalendarDayCount::default()
            })
            .collect();
        Self {
            year,
            month: clamped_month,
            grid_start,
            grid_end,
            days,
            total_overdue_count: 0,
            total_past_planned_count: 0,
            today_due_count: 0,
            today_planned_count: 0,
            today_deferred_count: 0,
            total_future_count: 0,
        }
    }

    /// O(1) lookup of per-day counts for `date` when it falls inside `[grid_start..=grid_end]`.
    pub fn counts_for(&self, date: NaiveDate) -> Option<&ForecastCalendarDayCount> {
        if date < self.grid_start || date > self.grid_end {
            return None;
        }
        let idx = (date - self.grid_start).num_days() as usize;
        self.days.get(idx).filter(|entry| entry.date == date)
    }
}

/// Forecast snapshot paired with an explicit [`ForecastDayBucket`] for an arbitrary `anchor_date`
/// selected from the mini month calendar (including past dates and dates beyond the default
/// 14-day horizon, `OPT-26`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForecastAnchorSnapshot {
    /// Standard `today`-anchored Forecast snapshot (`past_overdue`, `past_planned`, `days`,
    /// `future`, `future_planned`, `today_focus_items`).
    pub snapshot: ForecastSnapshot,
    /// Arbitrary calendar date selected in the mini month calendar.
    pub anchor_date: NaiveDate,
    /// Complete single-day bucket for `anchor_date` (due, deferred-available, coalesced dual-date,
    /// and standalone planned entries).
    pub anchor_bucket: ForecastDayBucket,
}

impl Storage {
    /// Reads the persisted Forecast Tag UUID from `settings.forecast_tag_id` (`OPT-15`).
    ///
    /// Returns `Ok(None)` when absent, empty, `null`, or malformed.
    pub fn get_forecast_tag_id(&self) -> CoreResult<Option<Uuid>> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value_json FROM settings WHERE key = ?1",
                [SETTING_FORECAST_TAG_ID],
                |row| row.get(0),
            )
            .optional()?;
        let Some(raw) = raw else {
            return Ok(None);
        };
        Ok(parse_forecast_tag_id_json(&raw))
    }

    /// Persists or clears the Forecast Tag UUID in `settings.forecast_tag_id` (`OPT-15`).
    pub fn set_forecast_tag_id(&mut self, tag_id: Option<Uuid>) -> CoreResult<()> {
        match tag_id {
            Some(id) => self.set_setting_string(SETTING_FORECAST_TAG_ID, &id.to_string()),
            None => self.set_setting_string(SETTING_FORECAST_TAG_ID, ""),
        }
    }

    /// Reads whether Forecast should include effectively flagged tasks in Today from
    /// `settings.forecast_show_flagged` (`OPT-15`), defaulting to `false`.
    pub fn get_forecast_show_flagged(&self) -> CoreResult<bool> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value_json FROM settings WHERE key = ?1",
                [SETTING_FORECAST_SHOW_FLAGGED],
                |row| row.get(0),
            )
            .optional()?;
        let Some(raw) = raw else {
            return Ok(false);
        };
        Ok(parse_forecast_bool_json(&raw).unwrap_or(false))
    }

    /// Persists whether Forecast includes effectively flagged tasks in Today to
    /// `settings.forecast_show_flagged` (`OPT-15`).
    pub fn set_forecast_show_flagged(&mut self, show_flagged: bool) -> CoreResult<()> {
        self.set_setting_string(
            SETTING_FORECAST_SHOW_FLAGGED,
            if show_flagged { "true" } else { "false" },
        )
    }

    /// Reads whether Forecast should include planned dates (`effective_planned_at`) from
    /// `settings.forecast_show_planned` (`OPT-17`), defaulting to `true` (OmniFocus 4.7+).
    pub fn get_forecast_show_planned(&self) -> CoreResult<bool> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value_json FROM settings WHERE key = ?1",
                [SETTING_FORECAST_SHOW_PLANNED],
                |row| row.get(0),
            )
            .optional()?;
        let Some(raw) = raw else {
            return Ok(true);
        };
        Ok(parse_forecast_bool_json(&raw).unwrap_or(true))
    }

    /// Persists whether Forecast includes planned dates (`effective_planned_at`) to
    /// `settings.forecast_show_planned` (`OPT-17`).
    pub fn set_forecast_show_planned(&mut self, show_planned: bool) -> CoreResult<()> {
        self.set_setting_string(
            SETTING_FORECAST_SHOW_PLANNED,
            if show_planned { "true" } else { "false" },
        )
    }

    /// Loads Forecast Tag, Flagged, and Planned options from persisted workspace settings
    /// (`OPT-15`, `OPT-17`).
    pub fn get_forecast_query_options(&self) -> CoreResult<ForecastQueryOptions> {
        Ok(ForecastQueryOptions {
            forecast_tag_id: self.get_forecast_tag_id()?,
            include_flagged: self.get_forecast_show_flagged()?,
            include_planned: self.get_forecast_show_planned()?,
        })
    }

    /// Builds the Forecast view snapshot (`F-51`) starting at `today` for `horizon_days`
    /// consecutive calendar days (e.g., [`DEFAULT_FORECAST_HORIZON_DAYS`](crate::domain::DEFAULT_FORECAST_HORIZON_DAYS) = 14),
    /// filtering tasks by `filter` evaluated at `now_local`.
    ///
    /// Dual-date handling:
    /// - Tasks with `effective_defer_at` and `effective_due_at` on **different** dates appear
    ///   in their defer date bucket as [`ForecastEntryKind::DeferredAvailable`] and in their
    ///   due date bucket (or `past_overdue`) as [`ForecastEntryKind::Due`].
    /// - When both `effective_defer_at` and `effective_due_at` fall on the **same** calendar date
    ///   (and the due time is not already in `past_overdue`), they coalesce into a single
    ///   [`ForecastEntryKind::DeferredAndDue`] entry while incrementing both `due_count` and
    ///   `deferred_count`.
    /// - Past defer dates (`effective_defer_at.date() < today`) are already elapsed start dates
    ///   and are never placed into `past_overdue`.
    pub fn get_forecast_view(
        &self,
        today: NaiveDate,
        horizon_days: u32,
        filter: TaskViewFilter,
        now_local: NaiveDateTime,
    ) -> CoreResult<ForecastView> {
        self.get_forecast_snapshot(
            today,
            horizon_days,
            filter,
            now_local,
            ForecastQueryOptions::default(),
        )
        .map(|snapshot| snapshot.view)
    }

    /// Builds an enhanced Forecast snapshot (`OPT-15`) in a single evaluation pass, combining the
    /// chronological schedule buckets with deduplicated [`ForecastSnapshot::today_focus_items`]
    /// matched by `options.forecast_tag_id` and/or `options.include_flagged`.
    ///
    /// Deduplication & filtering guarantees for `today_focus_items`:
    /// - Excludes completed/dropped tasks (including closed projects and closed ancestors),
    ///   tasks in `OnHold` projects, and tasks carrying any `OnHold` tag (direct or inherited).
    /// - Respects `filter` (`NextOnly`, `AvailableOnly`, `Remaining`, `All`).
    /// - Strictly deduplicates against `past_overdue` and Today's regular bucket (`days[0]`):
    ///   tasks already due today, overdue, or becoming deferred-available today stay in their
    ///   scheduled bucket and never appear a second time in `today_focus_items`.
    pub fn get_forecast_snapshot(
        &self,
        today: NaiveDate,
        horizon_days: u32,
        filter: TaskViewFilter,
        now_local: NaiveDateTime,
        options: ForecastQueryOptions,
    ) -> CoreResult<ForecastSnapshot> {
        let all_views = evaluate_all_active_workspace_tasks(&self.conn, now_local)?;
        Ok(build_forecast_snapshot_from_views(
            all_views,
            today,
            horizon_days,
            filter,
            now_local,
            options,
        ))
    }

    /// Convenience wrapper that loads [`ForecastQueryOptions`] from workspace `settings` and runs
    /// [`Storage::get_forecast_snapshot`].
    pub fn get_forecast_snapshot_from_settings(
        &self,
        today: NaiveDate,
        horizon_days: u32,
        filter: TaskViewFilter,
        now_local: NaiveDateTime,
    ) -> CoreResult<ForecastSnapshot> {
        let options = self.get_forecast_query_options()?;
        self.get_forecast_snapshot(today, horizon_days, filter, now_local, options)
    }

    /// Computes per-day task distribution counts for a calendar month and its 6×7 mini-calendar
    /// adjacent leading/trailing days in a single evaluation pass (`OPT-26`).
    pub fn get_forecast_month_day_counts(
        &self,
        year: i32,
        month: u32,
        filter: TaskViewFilter,
        now_local: NaiveDateTime,
        options: ForecastQueryOptions,
    ) -> CoreResult<ForecastMonthDayCounts> {
        self.get_forecast_month_day_counts_scoped(year, month, filter, now_local, options, None)
    }

    /// Convenience wrapper that loads [`ForecastQueryOptions`] from workspace `settings` and runs
    /// [`Storage::get_forecast_month_day_counts`] (`OPT-26`).
    pub fn get_forecast_month_day_counts_from_settings(
        &self,
        year: i32,
        month: u32,
        filter: TaskViewFilter,
        now_local: NaiveDateTime,
    ) -> CoreResult<ForecastMonthDayCounts> {
        let options = self.get_forecast_query_options()?;
        self.get_forecast_month_day_counts(year, month, filter, now_local, options)
    }

    /// Single-pass monthly calendar day-count query with optional Focus project scope filtering
    /// (`OPT-26`, compatible with `OPT-14` Focus mode).
    pub fn get_forecast_month_day_counts_scoped(
        &self,
        year: i32,
        month: u32,
        filter: TaskViewFilter,
        now_local: NaiveDateTime,
        options: ForecastQueryOptions,
        allowed_project_ids: Option<&HashSet<Uuid>>,
    ) -> CoreResult<ForecastMonthDayCounts> {
        let all_views = evaluate_all_active_workspace_tasks(&self.conn, now_local)?;
        let mut counts = ForecastMonthDayCounts::empty_for_month(year, month);
        let grid_start = counts.grid_start;
        let grid_end = counts.grid_end;
        let today = now_local.date();

        for view in &all_views {
            if let Some(allowed) = allowed_project_ids
                && !view
                    .task
                    .project_id
                    .is_some_and(|pid| allowed.contains(&pid))
            {
                continue;
            }
            if !filter.matches(
                view.availability,
                view.is_next_action,
                view.is_effectively_closed(),
            ) {
                continue;
            }

            let closed = view.is_effectively_closed();
            let mut has_future_schedule = false;

            if let Some(due_dt) = &view.effective.effective_due_at {
                let due_date = due_dt.date();
                if !closed && due_dt.to_naive() < now_local {
                    counts.total_overdue_count += 1;
                    if due_date >= grid_start && due_date <= grid_end {
                        let idx = (due_date - grid_start).num_days() as usize;
                        if let Some(day) = counts.days.get_mut(idx) {
                            day.overdue_count += 1;
                        }
                    }
                } else if !closed || due_date >= today {
                    if due_date == today {
                        counts.today_due_count += 1;
                    } else if due_date > today {
                        has_future_schedule = true;
                    }
                    if due_date >= grid_start && due_date <= grid_end {
                        let idx = (due_date - grid_start).num_days() as usize;
                        if let Some(day) = counts.days.get_mut(idx) {
                            day.due_count += 1;
                        }
                    }
                }
            }

            if options.include_planned
                && let Some(planned_dt) = &view.effective.effective_planned_at
            {
                let planned_date = planned_dt.date();
                if planned_date < today {
                    if !closed {
                        counts.total_past_planned_count += 1;
                        if planned_date >= grid_start && planned_date <= grid_end {
                            let idx = (planned_date - grid_start).num_days() as usize;
                            if let Some(day) = counts.days.get_mut(idx) {
                                day.planned_count += 1;
                            }
                        }
                    }
                } else {
                    if planned_date == today {
                        counts.today_planned_count += 1;
                    } else if planned_date > today {
                        has_future_schedule = true;
                    }
                    if planned_date >= grid_start && planned_date <= grid_end {
                        let idx = (planned_date - grid_start).num_days() as usize;
                        if let Some(day) = counts.days.get_mut(idx) {
                            day.planned_count += 1;
                        }
                    }
                }
            }

            if let Some(defer_dt) = &view.effective.effective_defer_at {
                let defer_date = defer_dt.date();
                if defer_date >= today {
                    if defer_date == today {
                        counts.today_deferred_count += 1;
                    } else {
                        has_future_schedule = true;
                    }
                    if defer_date >= grid_start && defer_date <= grid_end {
                        let idx = (defer_date - grid_start).num_days() as usize;
                        if let Some(day) = counts.days.get_mut(idx) {
                            day.deferred_count += 1;
                        }
                    }
                }
            }

            if has_future_schedule {
                counts.total_future_count += 1;
            }
        }

        Ok(counts)
    }

    /// Queries the complete Forecast day bucket for any arbitrary `anchor_date` (past, within
    /// the 14-day horizon, or arbitrarily far in the future, `OPT-26`).
    pub fn get_forecast_day_bucket(
        &self,
        anchor_date: NaiveDate,
        filter: TaskViewFilter,
        now_local: NaiveDateTime,
        options: ForecastQueryOptions,
    ) -> CoreResult<ForecastDayBucket> {
        let all_views = evaluate_all_active_workspace_tasks(&self.conn, now_local)?;
        Ok(build_forecast_day_bucket_from_views(
            &all_views,
            anchor_date,
            filter,
            now_local,
            options,
        ))
    }

    /// Convenience wrapper that loads [`ForecastQueryOptions`] from workspace `settings` and runs
    /// [`Storage::get_forecast_day_bucket`] (`OPT-26`).
    pub fn get_forecast_day_bucket_from_settings(
        &self,
        anchor_date: NaiveDate,
        filter: TaskViewFilter,
        now_local: NaiveDateTime,
    ) -> CoreResult<ForecastDayBucket> {
        let options = self.get_forecast_query_options()?;
        self.get_forecast_day_bucket(anchor_date, filter, now_local, options)
    }

    /// Single-pass query returning both the standard `today`-based [`ForecastSnapshot`] and the
    /// exact [`ForecastDayBucket`] for an arbitrary `anchor_date` selected from the mini month
    /// calendar (`OPT-26`).
    pub fn get_forecast_snapshot_at_anchor(
        &self,
        today: NaiveDate,
        anchor_date: NaiveDate,
        horizon_days: u32,
        filter: TaskViewFilter,
        now_local: NaiveDateTime,
        options: ForecastQueryOptions,
    ) -> CoreResult<ForecastAnchorSnapshot> {
        let all_views = evaluate_all_active_workspace_tasks(&self.conn, now_local)?;
        let anchor_bucket = build_forecast_day_bucket_from_views(
            &all_views,
            anchor_date,
            filter,
            now_local,
            options,
        );
        let snapshot = build_forecast_snapshot_from_views(
            all_views,
            today,
            horizon_days,
            filter,
            now_local,
            options,
        );
        Ok(ForecastAnchorSnapshot {
            snapshot,
            anchor_date,
            anchor_bucket,
        })
    }

    /// Convenience wrapper that loads [`ForecastQueryOptions`] from workspace `settings` and runs
    /// [`Storage::get_forecast_snapshot_at_anchor`] (`OPT-26`).
    pub fn get_forecast_snapshot_at_anchor_from_settings(
        &self,
        today: NaiveDate,
        anchor_date: NaiveDate,
        horizon_days: u32,
        filter: TaskViewFilter,
        now_local: NaiveDateTime,
    ) -> CoreResult<ForecastAnchorSnapshot> {
        let options = self.get_forecast_query_options()?;
        self.get_forecast_snapshot_at_anchor(
            today,
            anchor_date,
            horizon_days,
            filter,
            now_local,
            options,
        )
    }
}

fn build_forecast_day_bucket_from_views(
    all_views: &[TaskItemView],
    anchor_date: NaiveDate,
    filter: TaskViewFilter,
    now_local: NaiveDateTime,
    options: ForecastQueryOptions,
) -> ForecastDayBucket {
    let today = now_local.date();
    let mut bucket = ForecastDayBucket {
        date: anchor_date,
        is_today: anchor_date == today,
        due_count: 0,
        deferred_count: 0,
        planned_count: 0,
        items: Vec::new(),
        planned_items: Vec::new(),
    };

    for view in all_views {
        if !filter.matches(
            view.availability,
            view.is_next_action,
            view.is_effectively_closed(),
        ) {
            continue;
        }
        let closed = view.is_effectively_closed();

        let due_on_anchor = view
            .effective
            .effective_due_at
            .as_ref()
            .filter(|d| d.date() == anchor_date && (!closed || anchor_date >= today))
            .cloned();
        let defer_on_anchor = view
            .effective
            .effective_defer_at
            .as_ref()
            .filter(|d| d.date() == anchor_date && d.date() >= today)
            .cloned();
        let planned_on_anchor = if options.include_planned {
            view.effective
                .effective_planned_at
                .as_ref()
                .filter(|d| d.date() == anchor_date && (!closed || anchor_date >= today))
                .cloned()
        } else {
            None
        };

        let has_planned = planned_on_anchor.is_some();

        match (due_on_anchor, defer_on_anchor) {
            (Some(due_dt), Some(_)) => {
                bucket.due_count += 1;
                bucket.deferred_count += 1;
                if has_planned {
                    bucket.planned_count += 1;
                }
                bucket.items.push(ForecastItem {
                    task: view.clone(),
                    kind: ForecastEntryKind::DeferredAndDue,
                    bucket_time: due_dt,
                    has_planned,
                    is_planned_entry: false,
                });
            }
            (Some(due_dt), None) => {
                bucket.due_count += 1;
                if has_planned {
                    bucket.planned_count += 1;
                }
                bucket.items.push(ForecastItem {
                    task: view.clone(),
                    kind: ForecastEntryKind::Due,
                    bucket_time: due_dt,
                    has_planned,
                    is_planned_entry: false,
                });
            }
            (None, Some(defer_dt)) => {
                bucket.deferred_count += 1;
                if has_planned {
                    bucket.planned_count += 1;
                }
                bucket.items.push(ForecastItem {
                    task: view.clone(),
                    kind: ForecastEntryKind::DeferredAvailable,
                    bucket_time: defer_dt,
                    has_planned,
                    is_planned_entry: false,
                });
            }
            (None, None) => {
                if let Some(planned_dt) = planned_on_anchor {
                    bucket.planned_count += 1;
                    bucket.planned_items.push(ForecastItem {
                        task: view.clone(),
                        kind: ForecastEntryKind::DeferredAvailable,
                        bucket_time: planned_dt,
                        has_planned: true,
                        is_planned_entry: true,
                    });
                }
            }
        }
    }

    sort_forecast_items(&mut bucket.items);
    sort_forecast_items(&mut bucket.planned_items);
    bucket
}

fn build_forecast_snapshot_from_views(
    all_views: Vec<TaskItemView>,
    today: NaiveDate,
    horizon_days: u32,
    filter: TaskViewFilter,
    now_local: NaiveDateTime,
    options: ForecastQueryOptions,
) -> ForecastSnapshot {
    let mut days: Vec<ForecastDayBucket> = Vec::with_capacity(horizon_days as usize);
    for offset in 0..horizon_days {
        let Some(delta) = TimeDelta::try_days(i64::from(offset)) else {
            break;
        };
        let Some(date) = today.checked_add_signed(delta) else {
            break;
        };
        days.push(ForecastDayBucket {
            date,
            is_today: offset == 0,
            due_count: 0,
            deferred_count: 0,
            planned_count: 0,
            items: Vec::new(),
            planned_items: Vec::new(),
        });
    }

    let horizon_end = days.last().and_then(|b| b.date.succ_opt()).unwrap_or(today);

    let mut past_overdue: Vec<ForecastItem> = Vec::new();
    let mut past_planned: Vec<ForecastItem> = Vec::new();
    let mut future: Vec<ForecastItem> = Vec::new();
    let mut future_planned: Vec<ForecastItem> = Vec::new();
    let mut today_focus_items: Vec<ForecastFocusItem> = Vec::new();
    let mut seen_focus_ids: HashSet<Uuid> = HashSet::new();

    let focus_enabled = options.forecast_tag_id.is_some() || options.include_flagged;

    for view in all_views {
        if !filter.matches(
            view.availability,
            view.is_next_action,
            view.is_effectively_closed(),
        ) {
            continue;
        }

        let due = view.effective.effective_due_at.clone();
        let defer = view.effective.effective_defer_at.clone();
        let planned = if options.include_planned {
            view.effective.effective_planned_at.clone()
        } else {
            None
        };
        let closed = view.is_effectively_closed();

        // Determine where `due` lands (if present).
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum DuePlacement {
            None,
            PastOverdue,
            DayIndex(usize),
            Future,
        }

        let due_placement = match &due {
            Some(due_dt) => {
                if !closed && due_dt.to_naive() < now_local {
                    DuePlacement::PastOverdue
                } else if due_dt.date() < today {
                    // Closed historical task with past due date under `TaskViewFilter::All`:
                    // do not report closed tasks as overdue.
                    DuePlacement::None
                } else if due_dt.date() < horizon_end {
                    let idx = (due_dt.date() - today).num_days() as usize;
                    DuePlacement::DayIndex(idx)
                } else {
                    DuePlacement::Future
                }
            }
            None => DuePlacement::None,
        };

        // Determine where `defer` lands (if present and on/after `today`).
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum DeferPlacement {
            None,
            DayIndex(usize),
            Future,
        }

        let defer_placement = match &defer {
            Some(defer_dt) if defer_dt.date() >= today => {
                if defer_dt.date() < horizon_end {
                    let idx = (defer_dt.date() - today).num_days() as usize;
                    DeferPlacement::DayIndex(idx)
                } else {
                    DeferPlacement::Future
                }
            }
            _ => DeferPlacement::None,
        };

        // Determine where `planned` lands (`OPT-17`; past planned dates never enter
        // `past_overdue` and never produce `TaskUrgency::Overdue`).
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum PlannedPlacement {
            None,
            PastPlanned,
            DayIndex(usize),
            Future,
        }

        let planned_placement = match &planned {
            Some(planned_dt) => {
                if planned_dt.date() < today {
                    if closed {
                        PlannedPlacement::None
                    } else {
                        PlannedPlacement::PastPlanned
                    }
                } else if planned_dt.date() < horizon_end {
                    let idx = (planned_dt.date() - today).num_days() as usize;
                    PlannedPlacement::DayIndex(idx)
                } else {
                    PlannedPlacement::Future
                }
            }
            None => PlannedPlacement::None,
        };

        let placed_in_today_or_overdue =
            matches!(
                due_placement,
                DuePlacement::PastOverdue | DuePlacement::DayIndex(0)
            ) || matches!(defer_placement, DeferPlacement::DayIndex(0))
                || matches!(
                    planned_placement,
                    PlannedPlacement::PastPlanned | PlannedPlacement::DayIndex(0)
                );

        let focus_reason =
            if focus_enabled && !placed_in_today_or_overdue && is_task_focus_eligible(&view) {
                classify_focus_reason(&view, options)
            } else {
                None
            };

        if let Some(reason) = focus_reason
            && seen_focus_ids.insert(view.task.id)
        {
            today_focus_items.push(ForecastFocusItem {
                task: view.clone(),
                reason,
            });
        }

        if due.is_none() && defer.is_none() && planned_placement == PlannedPlacement::None {
            continue;
        }

        let planned_date = planned.as_ref().map(|d| d.date());
        let mut planned_coalesced = false;

        // Check same-day coalescing when both `due` and `defer` fall on the exact same date.
        match (due_placement, defer_placement) {
            (DuePlacement::DayIndex(due_idx), DeferPlacement::DayIndex(defer_idx))
                if due_idx == defer_idx =>
            {
                let due_dt = due.expect("due present");
                let has_planned = planned_placement == PlannedPlacement::DayIndex(due_idx);
                if has_planned {
                    planned_coalesced = true;
                }
                let bucket = &mut days[due_idx];
                bucket.due_count += 1;
                bucket.deferred_count += 1;
                if has_planned {
                    bucket.planned_count += 1;
                }
                bucket.items.push(ForecastItem {
                    task: view.clone(),
                    kind: ForecastEntryKind::DeferredAndDue,
                    bucket_time: due_dt,
                    has_planned,
                    is_planned_entry: false,
                });
            }
            (DuePlacement::Future, DeferPlacement::Future)
                if due.as_ref().map(|d| d.date()) == defer.as_ref().map(|d| d.date()) =>
            {
                let due_dt = due.expect("due present");
                let has_planned = planned_placement == PlannedPlacement::Future
                    && planned_date == Some(due_dt.date());
                if has_planned {
                    planned_coalesced = true;
                }
                future.push(ForecastItem {
                    task: view.clone(),
                    kind: ForecastEntryKind::DeferredAndDue,
                    bucket_time: due_dt,
                    has_planned,
                    is_planned_entry: false,
                });
            }
            (due_p, defer_p) => {
                match due_p {
                    DuePlacement::PastOverdue => {
                        let due_dt = due.expect("due present");
                        let has_planned = planned_placement == PlannedPlacement::PastPlanned;
                        if has_planned {
                            planned_coalesced = true;
                        }
                        past_overdue.push(ForecastItem {
                            task: view.clone(),
                            kind: ForecastEntryKind::Due,
                            bucket_time: due_dt,
                            has_planned,
                            is_planned_entry: false,
                        });
                    }
                    DuePlacement::DayIndex(idx) => {
                        let due_dt = due.expect("due present");
                        let has_planned = planned_placement == PlannedPlacement::DayIndex(idx);
                        if has_planned {
                            planned_coalesced = true;
                        }
                        let bucket = &mut days[idx];
                        bucket.due_count += 1;
                        if has_planned {
                            bucket.planned_count += 1;
                        }
                        bucket.items.push(ForecastItem {
                            task: view.clone(),
                            kind: ForecastEntryKind::Due,
                            bucket_time: due_dt,
                            has_planned,
                            is_planned_entry: false,
                        });
                    }
                    DuePlacement::Future => {
                        let due_dt = due.expect("due present");
                        let has_planned = planned_placement == PlannedPlacement::Future
                            && planned_date == Some(due_dt.date());
                        if has_planned {
                            planned_coalesced = true;
                        }
                        future.push(ForecastItem {
                            task: view.clone(),
                            kind: ForecastEntryKind::Due,
                            bucket_time: due_dt,
                            has_planned,
                            is_planned_entry: false,
                        });
                    }
                    DuePlacement::None => {}
                }

                match defer_p {
                    DeferPlacement::DayIndex(idx) => {
                        let defer_dt = defer.expect("defer present");
                        let has_planned = !planned_coalesced
                            && planned_placement == PlannedPlacement::DayIndex(idx);
                        if has_planned {
                            planned_coalesced = true;
                        }
                        let bucket = &mut days[idx];
                        bucket.deferred_count += 1;
                        if has_planned {
                            bucket.planned_count += 1;
                        }
                        bucket.items.push(ForecastItem {
                            task: view.clone(),
                            kind: ForecastEntryKind::DeferredAvailable,
                            bucket_time: defer_dt,
                            has_planned,
                            is_planned_entry: false,
                        });
                    }
                    DeferPlacement::Future => {
                        let defer_dt = defer.expect("defer present");
                        let has_planned = !planned_coalesced
                            && planned_placement == PlannedPlacement::Future
                            && planned_date == Some(defer_dt.date());
                        if has_planned {
                            planned_coalesced = true;
                        }
                        future.push(ForecastItem {
                            task: view.clone(),
                            kind: ForecastEntryKind::DeferredAvailable,
                            bucket_time: defer_dt,
                            has_planned,
                            is_planned_entry: false,
                        });
                    }
                    DeferPlacement::None => {}
                }
            }
        }

        if !planned_coalesced {
            match planned_placement {
                PlannedPlacement::PastPlanned => {
                    let planned_dt = planned.expect("planned present");
                    past_planned.push(ForecastItem {
                        task: view,
                        kind: ForecastEntryKind::DeferredAvailable,
                        bucket_time: planned_dt,
                        has_planned: true,
                        is_planned_entry: true,
                    });
                }
                PlannedPlacement::DayIndex(idx) => {
                    let planned_dt = planned.expect("planned present");
                    let bucket = &mut days[idx];
                    bucket.planned_count += 1;
                    bucket.planned_items.push(ForecastItem {
                        task: view,
                        kind: ForecastEntryKind::DeferredAvailable,
                        bucket_time: planned_dt,
                        has_planned: true,
                        is_planned_entry: true,
                    });
                }
                PlannedPlacement::Future => {
                    let planned_dt = planned.expect("planned present");
                    future_planned.push(ForecastItem {
                        task: view,
                        kind: ForecastEntryKind::DeferredAvailable,
                        bucket_time: planned_dt,
                        has_planned: true,
                        is_planned_entry: true,
                    });
                }
                PlannedPlacement::None => {}
            }
        }
    }

    sort_forecast_items(&mut past_overdue);
    sort_forecast_items(&mut past_planned);
    for bucket in &mut days {
        sort_forecast_items(&mut bucket.items);
        sort_forecast_items(&mut bucket.planned_items);
    }
    sort_forecast_items(&mut future);
    sort_forecast_items(&mut future_planned);
    sort_focus_items(&mut today_focus_items);

    ForecastSnapshot {
        view: ForecastView {
            today,
            horizon_days,
            past_overdue,
            past_planned,
            days,
            future,
            future_planned,
        },
        forecast_tag_id: options.forecast_tag_id,
        include_flagged: options.include_flagged,
        include_planned: options.include_planned,
        today_focus_items,
    }
}

fn is_task_focus_eligible(view: &TaskItemView) -> bool {
    if view.is_effectively_closed() {
        return false;
    }
    if view.project_status == Some(ProjectStatus::OnHold) {
        return false;
    }
    if matches!(
        view.block_reason,
        Some(BlockReason::ProjectOnHold | BlockReason::TagOnHold)
    ) {
        return false;
    }
    if view.tags.iter().any(|tag| tag.status == TagStatus::OnHold) {
        return false;
    }
    true
}

fn classify_focus_reason(
    view: &TaskItemView,
    options: ForecastQueryOptions,
) -> Option<ForecastFocusReason> {
    let matches_tag = options.forecast_tag_id.is_some_and(|tag_id| {
        view.tags
            .iter()
            .any(|tag| tag.id == tag_id && tag.status == TagStatus::Active)
    });
    let matches_flagged = options.include_flagged && view.effective.effective_flagged;
    match (matches_tag, matches_flagged) {
        (true, true) => Some(ForecastFocusReason::ForecastTagAndFlagged),
        (true, false) => Some(ForecastFocusReason::ForecastTag),
        (false, true) => Some(ForecastFocusReason::Flagged),
        (false, false) => None,
    }
}

fn parse_forecast_tag_id_json(raw: &str) -> Option<Uuid> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(serde_json::Value::Null) => None,
        Ok(serde_json::Value::String(text)) => {
            let s = text.trim();
            if s.is_empty() || s.eq_ignore_ascii_case("null") {
                None
            } else {
                Uuid::parse_str(s).ok()
            }
        }
        Ok(_) => None,
        Err(_) => {
            if trimmed.eq_ignore_ascii_case("null") {
                None
            } else {
                Uuid::parse_str(trimmed).ok()
            }
        }
    }
}

fn parse_forecast_bool_json(raw: &str) -> Option<bool> {
    let trimmed = raw.trim();
    match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(serde_json::Value::Bool(b)) => Some(b),
        Ok(serde_json::Value::String(text)) => parse_bool_token(&text),
        Ok(_) => None,
        Err(_) => parse_bool_token(trimmed),
    }
}

fn parse_bool_token(text: &str) -> Option<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" | "" => Some(false),
        _ => None,
    }
}

fn kind_sort_rank(kind: ForecastEntryKind) -> u8 {
    match kind {
        ForecastEntryKind::Due => 0,
        ForecastEntryKind::DeferredAndDue => 1,
        ForecastEntryKind::DeferredAvailable => 2,
    }
}

fn focus_reason_sort_rank(reason: ForecastFocusReason) -> u8 {
    match reason {
        ForecastFocusReason::ForecastTagAndFlagged => 0,
        ForecastFocusReason::ForecastTag => 1,
        ForecastFocusReason::Flagged => 2,
    }
}

fn sort_forecast_items(items: &mut [ForecastItem]) {
    items.sort_by(|a, b| {
        a.bucket_time
            .cmp(&b.bucket_time)
            .then_with(|| kind_sort_rank(a.kind).cmp(&kind_sort_rank(b.kind)))
            .then_with(|| a.task.task.sort_key.cmp(&b.task.task.sort_key))
            .then_with(|| a.task.task.created_at.cmp(&b.task.task.created_at))
            .then_with(|| a.task.task.id.cmp(&b.task.task.id))
    });
}

fn sort_focus_items(items: &mut [ForecastFocusItem]) {
    items.sort_by(|a, b| {
        focus_reason_sort_rank(a.reason)
            .cmp(&focus_reason_sort_rank(b.reason))
            .then_with(|| a.task.task.sort_key.cmp(&b.task.task.sort_key))
            .then_with(|| a.task.task.created_at.cmp(&b.task.task.created_at))
            .then_with(|| a.task.task.id.cmp(&b.task.task.id))
    });
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;
    use uuid::Uuid;

    use crate::{
        CreateProjectInput, CreateTagInput, CreateTaskInput, ForecastFocusReason,
        ForecastQueryOptions, ProjectStatus, ProjectType, SETTING_FORECAST_SHOW_FLAGGED,
        SETTING_FORECAST_TAG_ID, Storage, TagStatus, TaskLifecycleStatus, TaskViewFilter,
        UpdateProjectInput, UpdateTagInput, normalize_defer_at, normalize_due_at,
    };

    fn sample_today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 4).unwrap()
    }

    #[test]
    fn opt15_forecast_tag_and_show_flagged_settings_persist_and_reset() {
        let mut storage = Storage::open_in_memory().unwrap();

        // Defaults when unset
        assert_eq!(storage.get_forecast_tag_id().unwrap(), None);
        assert!(!storage.get_forecast_show_flagged().unwrap());
        assert_eq!(
            storage.get_forecast_query_options().unwrap(),
            ForecastQueryOptions {
                forecast_tag_id: None,
                include_flagged: false,
                include_planned: true,
            }
        );

        let tag = storage
            .create_tag(CreateTagInput {
                title: "今日重点".to_string(),
                ..CreateTagInput::default()
            })
            .unwrap();

        storage.set_forecast_tag_id(Some(tag.id)).unwrap();
        storage.set_forecast_show_flagged(true).unwrap();

        assert_eq!(storage.get_forecast_tag_id().unwrap(), Some(tag.id));
        assert!(storage.get_forecast_show_flagged().unwrap());
        assert_eq!(
            storage.get_setting_string(SETTING_FORECAST_TAG_ID).unwrap(),
            Some(tag.id.to_string())
        );
        assert_eq!(
            storage
                .get_setting_string(SETTING_FORECAST_SHOW_FLAGGED)
                .unwrap(),
            Some("true".to_string())
        );
        assert_eq!(
            storage.get_forecast_query_options().unwrap(),
            ForecastQueryOptions {
                forecast_tag_id: Some(tag.id),
                include_flagged: true,
                include_planned: true,
            }
        );

        // Clearing Forecast Tag & disabling flagged
        storage.set_forecast_tag_id(None).unwrap();
        storage.set_forecast_show_flagged(false).unwrap();
        assert_eq!(storage.get_forecast_tag_id().unwrap(), None);
        assert!(!storage.get_forecast_show_flagged().unwrap());

        // Malformed values fall back safely
        storage
            .set_setting_string(SETTING_FORECAST_TAG_ID, "not-a-uuid")
            .unwrap();
        storage
            .set_setting_string(SETTING_FORECAST_SHOW_FLAGGED, "invalid")
            .unwrap();
        assert_eq!(storage.get_forecast_tag_id().unwrap(), None);
        assert!(!storage.get_forecast_show_flagged().unwrap());
    }

    #[test]
    fn opt15_forecast_snapshot_matches_forecast_tag_flagged_and_inherited_flag() {
        let mut storage = Storage::open_in_memory().unwrap();
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();

        let focus_tag = storage
            .create_tag(CreateTagInput {
                title: "今日重点".to_string(),
                ..CreateTagInput::default()
            })
            .unwrap();
        let other_tag = storage
            .create_tag(CreateTagInput {
                title: "办公室".to_string(),
                ..CreateTagInput::default()
            })
            .unwrap();

        let flagged_project = storage
            .create_project(CreateProjectInput {
                title: "高优专项".to_string(),
                flagged: true,
                ..CreateProjectInput::default()
            })
            .unwrap();

        let tag_only = storage
            .create_task(CreateTaskInput {
                title: "柔性推进原型设计".to_string(),
                tag_ids: vec![focus_tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();
        let flag_only = storage
            .create_task(CreateTaskInput {
                title: "直接标旗待办".to_string(),
                flagged: true,
                tag_ids: vec![other_tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();
        let inherited_flag = storage
            .create_task(CreateTaskInput {
                title: "继承项目旗标任务".to_string(),
                project_id: Some(flagged_project.id),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let both_match = storage
            .create_task(CreateTaskInput {
                title: "预测标签且已标注".to_string(),
                flagged: true,
                tag_ids: vec![focus_tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();
        let unrelated = storage
            .create_task(CreateTaskInput {
                title: "普通无标签收件箱任务".to_string(),
                tag_ids: vec![other_tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();

        // 1. Forecast Tag only
        let tag_snap = storage
            .get_forecast_snapshot(
                today,
                14,
                TaskViewFilter::Remaining,
                now,
                ForecastQueryOptions {
                    forecast_tag_id: Some(focus_tag.id),
                    include_flagged: false,
                    ..ForecastQueryOptions::default()
                },
            )
            .unwrap();
        let tag_ids: Vec<Uuid> = tag_snap
            .today_focus_items
            .iter()
            .map(|i| i.task.task.id)
            .collect();
        assert_eq!(tag_ids.len(), 2);
        assert!(tag_ids.contains(&tag_only.id));
        assert!(tag_ids.contains(&both_match.id));
        assert!(!tag_ids.contains(&flag_only.id));
        assert!(!tag_ids.contains(&unrelated.id));

        // 2. Flagged only (includes direct + inherited flag)
        let flag_snap = storage
            .get_forecast_snapshot(
                today,
                14,
                TaskViewFilter::Remaining,
                now,
                ForecastQueryOptions {
                    forecast_tag_id: None,
                    include_flagged: true,
                    ..ForecastQueryOptions::default()
                },
            )
            .unwrap();
        let flag_ids: Vec<Uuid> = flag_snap
            .today_focus_items
            .iter()
            .map(|i| i.task.task.id)
            .collect();
        assert_eq!(flag_ids.len(), 3);
        assert!(flag_ids.contains(&flag_only.id));
        assert!(flag_ids.contains(&inherited_flag.id));
        assert!(flag_ids.contains(&both_match.id));

        // 3. Combined: each task appears once with exact classification
        let combined = storage
            .get_forecast_snapshot(
                today,
                14,
                TaskViewFilter::Remaining,
                now,
                ForecastQueryOptions {
                    forecast_tag_id: Some(focus_tag.id),
                    include_flagged: true,
                    ..ForecastQueryOptions::default()
                },
            )
            .unwrap();
        assert_eq!(combined.today_focus_items.len(), 4);
        let reason_of = |id: Uuid| {
            combined
                .today_focus_items
                .iter()
                .find(|i| i.task.task.id == id)
                .map(|i| i.reason)
        };
        assert_eq!(
            reason_of(both_match.id),
            Some(ForecastFocusReason::ForecastTagAndFlagged)
        );
        assert_eq!(
            reason_of(tag_only.id),
            Some(ForecastFocusReason::ForecastTag)
        );
        assert_eq!(reason_of(flag_only.id), Some(ForecastFocusReason::Flagged));
        assert_eq!(
            reason_of(inherited_flag.id),
            Some(ForecastFocusReason::Flagged)
        );
        assert_eq!(reason_of(unrelated.id), None);
    }

    #[test]
    fn opt15_forecast_snapshot_strictly_deduplicates_against_overdue_today_due_and_today_defer() {
        let mut storage = Storage::open_in_memory().unwrap();
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();

        let focus_tag = storage
            .create_tag(CreateTagInput {
                title: "今日重点".to_string(),
                ..CreateTagInput::default()
            })
            .unwrap();

        let overdue_tagged = storage
            .create_task(CreateTaskInput {
                title: "逾期且带预测标签".to_string(),
                due_at: Some(normalize_due_at("2026-12-03T18:00").unwrap()),
                flagged: true,
                tag_ids: vec![focus_tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();
        let today_due_tagged = storage
            .create_task(CreateTaskInput {
                title: "今日截止且带预测标签".to_string(),
                due_at: Some(normalize_due_at("2026-12-04T18:00").unwrap()),
                flagged: true,
                tag_ids: vec![focus_tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();
        let today_defer_tagged = storage
            .create_task(CreateTaskInput {
                title: "今日推迟生效且带预测标签".to_string(),
                defer_at: Some(normalize_defer_at("2026-12-04T08:00").unwrap()),
                tag_ids: vec![focus_tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();
        let flexible_unscheduled = storage
            .create_task(CreateTaskInput {
                title: "无日期的今日重点".to_string(),
                tag_ids: vec![focus_tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();
        let future_due_tagged = storage
            .create_task(CreateTaskInput {
                title: "下周截止但今天想先做".to_string(),
                due_at: Some(normalize_due_at("2026-12-10T18:00").unwrap()),
                tag_ids: vec![focus_tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();

        let snap = storage
            .get_forecast_snapshot(
                today,
                14,
                TaskViewFilter::Remaining,
                now,
                ForecastQueryOptions {
                    forecast_tag_id: Some(focus_tag.id),
                    include_flagged: true,
                    ..ForecastQueryOptions::default()
                },
            )
            .unwrap();

        assert_eq!(snap.view.past_overdue.len(), 1);
        assert_eq!(snap.view.past_overdue[0].task.task.id, overdue_tagged.id);
        assert_eq!(snap.view.days[0].items.len(), 2);

        let focus_ids: Vec<Uuid> = snap
            .today_focus_items
            .iter()
            .map(|item| item.task.task.id)
            .collect();
        assert!(!focus_ids.contains(&overdue_tagged.id));
        assert!(!focus_ids.contains(&today_due_tagged.id));
        assert!(!focus_ids.contains(&today_defer_tagged.id));
        assert!(focus_ids.contains(&flexible_unscheduled.id));
        assert!(focus_ids.contains(&future_due_tagged.id));
        assert_eq!(focus_ids.len(), 2);
    }

    #[test]
    fn opt15_forecast_snapshot_excludes_completed_dropped_and_on_hold_items() {
        let mut storage = Storage::open_in_memory().unwrap();
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();

        let focus_tag = storage
            .create_tag(CreateTagInput {
                title: "今日重点".to_string(),
                ..CreateTagInput::default()
            })
            .unwrap();
        let on_hold_tag = storage
            .create_tag(CreateTagInput {
                title: "等待外部回复".to_string(),
                status: TagStatus::OnHold,
                ..CreateTagInput::default()
            })
            .unwrap();
        let on_hold_project = storage
            .create_project(CreateProjectInput {
                title: "暂停项目".to_string(),
                ..CreateProjectInput::default()
            })
            .unwrap();
        storage
            .update_project(
                on_hold_project.id,
                UpdateProjectInput {
                    status: Some(ProjectStatus::OnHold),
                    ..UpdateProjectInput::default()
                },
            )
            .unwrap();

        let active_ok = storage
            .create_task(CreateTaskInput {
                title: "正常活跃今日重点".to_string(),
                flagged: true,
                tag_ids: vec![focus_tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();
        let completed_task = storage
            .create_task(CreateTaskInput {
                title: "已完成任务".to_string(),
                flagged: true,
                tag_ids: vec![focus_tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();
        storage
            .set_task_status(completed_task.id, TaskLifecycleStatus::Completed)
            .unwrap();

        let dropped_task = storage
            .create_task(CreateTaskInput {
                title: "已放弃任务".to_string(),
                flagged: true,
                tag_ids: vec![focus_tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();
        storage
            .set_task_status(dropped_task.id, TaskLifecycleStatus::Dropped)
            .unwrap();

        let in_on_hold_project = storage
            .create_task(CreateTaskInput {
                title: "搁置项目中的标旗任务".to_string(),
                project_id: Some(on_hold_project.id),
                flagged: true,
                tag_ids: vec![focus_tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();
        let with_on_hold_tag = storage
            .create_task(CreateTaskInput {
                title: "带搁置标签的重点任务".to_string(),
                flagged: true,
                tag_ids: vec![focus_tag.id, on_hold_tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();

        // Even under TaskViewFilter::All and Remaining, closed & on-hold items stay out of today_focus_items
        for filter in [TaskViewFilter::Remaining, TaskViewFilter::All] {
            let snap = storage
                .get_forecast_snapshot(
                    today,
                    14,
                    filter,
                    now,
                    ForecastQueryOptions {
                        forecast_tag_id: Some(focus_tag.id),
                        include_flagged: true,
                        ..ForecastQueryOptions::default()
                    },
                )
                .unwrap();
            let ids: Vec<Uuid> = snap
                .today_focus_items
                .iter()
                .map(|i| i.task.task.id)
                .collect();
            assert_eq!(ids, vec![active_ok.id]);
            assert!(!ids.contains(&completed_task.id));
            assert!(!ids.contains(&dropped_task.id));
            assert!(!ids.contains(&in_on_hold_project.id));
            assert!(!ids.contains(&with_on_hold_tag.id));
        }

        // If the Forecast Tag itself is placed OnHold, tasks carrying it are excluded
        storage
            .update_tag(
                focus_tag.id,
                UpdateTagInput {
                    status: Some(TagStatus::OnHold),
                    ..UpdateTagInput::default()
                },
            )
            .unwrap();
        let snap_tag_on_hold = storage
            .get_forecast_snapshot(
                today,
                14,
                TaskViewFilter::Remaining,
                now,
                ForecastQueryOptions {
                    forecast_tag_id: Some(focus_tag.id),
                    include_flagged: true,
                    ..ForecastQueryOptions::default()
                },
            )
            .unwrap();
        assert!(snap_tag_on_hold.today_focus_items.is_empty());

        // Reactivating the project & tag restores eligibility
        storage
            .update_tag(
                focus_tag.id,
                UpdateTagInput {
                    status: Some(TagStatus::Active),
                    ..UpdateTagInput::default()
                },
            )
            .unwrap();
        storage
            .update_project(
                on_hold_project.id,
                UpdateProjectInput {
                    status: Some(ProjectStatus::Active),
                    ..UpdateProjectInput::default()
                },
            )
            .unwrap();
        let snap_restored = storage
            .get_forecast_snapshot(
                today,
                14,
                TaskViewFilter::Remaining,
                now,
                ForecastQueryOptions {
                    forecast_tag_id: Some(focus_tag.id),
                    include_flagged: true,
                    ..ForecastQueryOptions::default()
                },
            )
            .unwrap();
        let restored_ids: Vec<Uuid> = snap_restored
            .today_focus_items
            .iter()
            .map(|i| i.task.task.id)
            .collect();
        assert!(restored_ids.contains(&active_ok.id));
        assert!(restored_ids.contains(&in_on_hold_project.id));
    }

    #[test]
    fn opt15_forecast_snapshot_respects_available_and_next_only_filters() {
        let mut storage = Storage::open_in_memory().unwrap();
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();

        let focus_tag = storage
            .create_tag(CreateTagInput {
                title: "今日重点".to_string(),
                ..CreateTagInput::default()
            })
            .unwrap();
        let seq_proj = storage
            .create_project(CreateProjectInput {
                title: "顺序发布流程".to_string(),
                project_type: ProjectType::Sequential,
                ..CreateProjectInput::default()
            })
            .unwrap();

        let first = storage
            .create_task(CreateTaskInput {
                title: "步骤一：准备构建".to_string(),
                project_id: Some(seq_proj.id),
                tag_ids: vec![focus_tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();
        let second = storage
            .create_task(CreateTaskInput {
                title: "步骤二：等待步骤一".to_string(),
                project_id: Some(seq_proj.id),
                tag_ids: vec![focus_tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();

        let opts = ForecastQueryOptions {
            forecast_tag_id: Some(focus_tag.id),
            include_flagged: false,
            ..ForecastQueryOptions::default()
        };
        let remaining = storage
            .get_forecast_snapshot(today, 14, TaskViewFilter::Remaining, now, opts)
            .unwrap();
        assert_eq!(remaining.today_focus_items.len(), 2);

        let available = storage
            .get_forecast_snapshot(today, 14, TaskViewFilter::AvailableOnly, now, opts)
            .unwrap();
        let avail_ids: Vec<Uuid> = available
            .today_focus_items
            .iter()
            .map(|i| i.task.task.id)
            .collect();
        assert_eq!(avail_ids, vec![first.id]);
        assert!(!avail_ids.contains(&second.id));
    }

    #[test]
    fn opt15_forecast_snapshot_from_settings_reads_persisted_options() {
        let mut storage = Storage::open_in_memory().unwrap();
        let today = sample_today();
        let now = today.and_hms_opt(9, 0, 0).unwrap();

        let focus_tag = storage
            .create_tag(CreateTagInput {
                title: "今日重点".to_string(),
                ..CreateTagInput::default()
            })
            .unwrap();
        let tagged = storage
            .create_task(CreateTaskInput {
                title: "持久化预测标签命中项".to_string(),
                tag_ids: vec![focus_tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();

        storage.set_forecast_tag_id(Some(focus_tag.id)).unwrap();
        storage.set_forecast_show_flagged(true).unwrap();

        let snap = storage
            .get_forecast_snapshot_from_settings(today, 14, TaskViewFilter::Remaining, now)
            .unwrap();
        assert_eq!(snap.forecast_tag_id, Some(focus_tag.id));
        assert!(snap.include_flagged);
        assert_eq!(snap.today_focus_items.len(), 1);
        assert_eq!(snap.today_focus_items[0].task.task.id, tagged.id);

        // Legacy get_forecast_view remains identical to snap.view
        let legacy = storage
            .get_forecast_view(today, 14, TaskViewFilter::Remaining, now)
            .unwrap();
        assert_eq!(legacy, snap.view);
    }

    #[test]
    fn opt17_forecast_show_planned_setting_defaults_true_and_toggles() {
        let mut storage = Storage::open_in_memory().unwrap();

        // OmniFocus 4.7+ default: planned dates shown in Forecast by default.
        assert!(storage.get_forecast_show_planned().unwrap());
        assert!(
            storage
                .get_forecast_query_options()
                .unwrap()
                .include_planned
        );

        storage.set_forecast_show_planned(false).unwrap();
        assert!(!storage.get_forecast_show_planned().unwrap());
        assert_eq!(
            storage
                .get_setting_string(crate::SETTING_FORECAST_SHOW_PLANNED)
                .unwrap(),
            Some("false".to_string())
        );
        assert!(
            !storage
                .get_forecast_query_options()
                .unwrap()
                .include_planned
        );

        storage.set_forecast_show_planned(true).unwrap();
        assert!(storage.get_forecast_show_planned().unwrap());
        assert_eq!(
            storage
                .get_setting_string(crate::SETTING_FORECAST_SHOW_PLANNED)
                .unwrap(),
            Some("true".to_string())
        );

        // Malformed values fall back safely to `true`.
        storage
            .set_setting_string(crate::SETTING_FORECAST_SHOW_PLANNED, "not-a-bool")
            .unwrap();
        assert!(storage.get_forecast_show_planned().unwrap());
    }

    #[test]
    fn opt17_forecast_planned_date_bucketing_today_horizon_and_future() {
        let mut storage = Storage::open_in_memory().unwrap();
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();

        let planned_project = storage
            .create_project(CreateProjectInput {
                title: "季度推进项目".to_string(),
                planned_at: Some(normalize_defer_at("2026-12-06T09:00").unwrap()),
                ..CreateProjectInput::default()
            })
            .unwrap();

        let today_planned = storage
            .create_task(CreateTaskInput {
                title: "今天计划推进".to_string(),
                planned_at: Some(normalize_defer_at("2026-12-04T09:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let inherited_planned = storage
            .create_task(CreateTaskInput {
                title: "继承项目计划日期".to_string(),
                project_id: Some(planned_project.id),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let future_planned = storage
            .create_task(CreateTaskInput {
                title: "远期计划任务".to_string(),
                planned_at: Some(normalize_defer_at("2026-12-28T09:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let snap = storage
            .get_forecast_snapshot_from_settings(today, 14, TaskViewFilter::Remaining, now)
            .unwrap();

        assert!(snap.include_planned);
        assert!(snap.view.past_overdue.is_empty());
        assert!(snap.view.past_planned.is_empty());

        // Day 0 (2026-12-04): standalone planned task
        assert_eq!(snap.view.days[0].planned_count, 1);
        assert_eq!(snap.view.days[0].due_count, 0);
        assert_eq!(snap.view.days[0].deferred_count, 0);
        assert_eq!(snap.view.days[0].planned_items.len(), 1);
        assert_eq!(
            snap.view.days[0].planned_items[0].task.task.id,
            today_planned.id
        );
        assert!(snap.view.days[0].planned_items[0].has_planned);
        assert!(snap.view.days[0].planned_items[0].is_planned_entry);
        assert!(snap.view.days[0].contains_task(today_planned.id));

        // Day 2 (2026-12-06): inherited planned date from owning project
        assert_eq!(snap.view.days[2].planned_count, 1);
        assert_eq!(snap.view.days[2].planned_items.len(), 1);
        assert_eq!(
            snap.view.days[2].planned_items[0].task.task.id,
            inherited_planned.id
        );

        // Beyond horizon: future_planned
        assert_eq!(snap.view.future_planned.len(), 1);
        assert_eq!(snap.view.future_planned[0].task.task.id, future_planned.id);
        assert!(snap.view.future_planned[0].has_planned);
        assert!(snap.view.future_planned[0].is_planned_entry);
    }

    #[test]
    fn opt17_forecast_past_planned_never_triggers_overdue_red_warning() {
        let mut storage = Storage::open_in_memory().unwrap();
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();

        let past_planned_open = storage
            .create_task(CreateTaskInput {
                title: "昨天计划但尚未完成".to_string(),
                planned_at: Some(normalize_defer_at("2026-12-02T09:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let past_planned_done = storage
            .create_task(CreateTaskInput {
                title: "已完成的历史计划任务".to_string(),
                planned_at: Some(normalize_defer_at("2026-12-01T09:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();
        storage
            .set_task_status(past_planned_done.id, TaskLifecycleStatus::Completed)
            .unwrap();

        for filter in [TaskViewFilter::Remaining, TaskViewFilter::All] {
            let snap = storage
                .get_forecast_snapshot_from_settings(today, 14, filter, now)
                .unwrap();

            // Must NEVER enter `past_overdue` and NEVER report `TaskUrgency::Overdue`.
            assert!(
                snap.view.past_overdue.is_empty(),
                "past planned tasks must never enter past_overdue"
            );
            assert_eq!(snap.view.past_planned.len(), 1);
            let entry = &snap.view.past_planned[0];
            assert_eq!(entry.task.task.id, past_planned_open.id);
            assert!(entry.has_planned);
            assert!(entry.is_planned_entry);
            assert_eq!(entry.task.urgency(now), crate::TaskUrgency::None);
        }
    }

    #[test]
    fn opt17_forecast_planned_strictly_deduplicates_with_same_day_due_defer_and_focus() {
        let mut storage = Storage::open_in_memory().unwrap();
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();

        let focus_tag = storage
            .create_tag(CreateTagInput {
                title: "今日重点".to_string(),
                ..CreateTagInput::default()
            })
            .unwrap();

        // 1. Same-day Due + Planned (today)
        let same_day_due_planned = storage
            .create_task(CreateTaskInput {
                title: "今日截止且今日计划".to_string(),
                due_at: Some(normalize_due_at("2026-12-04T18:00").unwrap()),
                planned_at: Some(normalize_defer_at("2026-12-04T09:00").unwrap()),
                flagged: true,
                tag_ids: vec![focus_tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();

        // 2. Same-day Defer + Planned (day +1)
        let same_day_defer_planned = storage
            .create_task(CreateTaskInput {
                title: "明日推迟且明日计划".to_string(),
                defer_at: Some(normalize_defer_at("2026-12-05T08:00").unwrap()),
                planned_at: Some(normalize_defer_at("2026-12-05T09:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        // 3. Same-day Defer + Due + Planned (day +2)
        let triple_same_day = storage
            .create_task(CreateTaskInput {
                title: "同日三段排期".to_string(),
                defer_at: Some(normalize_defer_at("2026-12-06T08:00").unwrap()),
                planned_at: Some(normalize_defer_at("2026-12-06T10:00").unwrap()),
                due_at: Some(normalize_due_at("2026-12-06T18:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        // 4. Past Overdue + Past Planned -> coalesced into past_overdue, not duplicated in past_planned
        let past_both = storage
            .create_task(CreateTaskInput {
                title: "已逾期且过去计划".to_string(),
                due_at: Some(normalize_due_at("2026-12-03T18:00").unwrap()),
                planned_at: Some(normalize_defer_at("2026-12-02T09:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        // 5. Today standalone planned + flagged + forecast tag -> deduplicated from today_focus_items
        let today_planned_tagged = storage
            .create_task(CreateTaskInput {
                title: "今日计划且标旗".to_string(),
                planned_at: Some(normalize_defer_at("2026-12-04T11:00").unwrap()),
                flagged: true,
                tag_ids: vec![focus_tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();

        let snap = storage
            .get_forecast_snapshot(
                today,
                14,
                TaskViewFilter::Remaining,
                now,
                ForecastQueryOptions {
                    forecast_tag_id: Some(focus_tag.id),
                    include_flagged: true,
                    include_planned: true,
                },
            )
            .unwrap();

        // Past: coalesced into past_overdue with has_planned == true; past_planned stays empty
        assert_eq!(snap.view.past_overdue.len(), 1);
        assert_eq!(snap.view.past_overdue[0].task.task.id, past_both.id);
        assert!(snap.view.past_overdue[0].has_planned);
        assert!(snap.view.past_planned.is_empty());

        // Day 0: due+planned coalesced in items, standalone today_planned_tagged in planned_items
        assert_eq!(snap.view.days[0].items.len(), 1);
        assert_eq!(
            snap.view.days[0].items[0].task.task.id,
            same_day_due_planned.id
        );
        assert!(snap.view.days[0].items[0].has_planned);
        assert!(!snap.view.days[0].items[0].is_planned_entry);
        assert_eq!(snap.view.days[0].planned_items.len(), 1);
        assert_eq!(
            snap.view.days[0].planned_items[0].task.task.id,
            today_planned_tagged.id
        );
        assert_eq!(snap.view.days[0].due_count, 1);
        assert_eq!(snap.view.days[0].planned_count, 2);

        // Neither task duplicates into today_focus_items
        assert!(snap.today_focus_items.is_empty());

        // Day 1: defer+planned coalesced cleanly
        assert_eq!(snap.view.days[1].items.len(), 1);
        assert_eq!(
            snap.view.days[1].items[0].task.task.id,
            same_day_defer_planned.id
        );
        assert!(snap.view.days[1].items[0].has_planned);
        assert!(snap.view.days[1].planned_items.is_empty());
        assert_eq!(snap.view.days[1].deferred_count, 1);
        assert_eq!(snap.view.days[1].planned_count, 1);

        // Day 2: defer+due+planned coalesced cleanly into single DeferredAndDue entry
        assert_eq!(snap.view.days[2].items.len(), 1);
        assert_eq!(snap.view.days[2].items[0].task.task.id, triple_same_day.id);
        assert_eq!(
            snap.view.days[2].items[0].kind,
            crate::ForecastEntryKind::DeferredAndDue
        );
        assert!(snap.view.days[2].items[0].has_planned);
        assert!(snap.view.days[2].planned_items.is_empty());
        assert_eq!(snap.view.days[2].due_count, 1);
        assert_eq!(snap.view.days[2].deferred_count, 1);
        assert_eq!(snap.view.days[2].planned_count, 1);
    }

    #[test]
    fn opt17_forecast_show_planned_false_hides_all_planned_entries_and_flags() {
        let mut storage = Storage::open_in_memory().unwrap();
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();

        storage
            .create_task(CreateTaskInput {
                title: "过去计划".to_string(),
                planned_at: Some(normalize_defer_at("2026-12-02T09:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let both = storage
            .create_task(CreateTaskInput {
                title: "今日截止且今日计划".to_string(),
                due_at: Some(normalize_due_at("2026-12-04T18:00").unwrap()),
                planned_at: Some(normalize_defer_at("2026-12-04T09:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();
        storage
            .create_task(CreateTaskInput {
                title: "远期计划".to_string(),
                planned_at: Some(normalize_defer_at("2026-12-30T09:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        storage.set_forecast_show_planned(false).unwrap();
        let snap = storage
            .get_forecast_snapshot_from_settings(today, 14, TaskViewFilter::Remaining, now)
            .unwrap();

        assert!(!snap.include_planned);
        assert!(snap.view.past_planned.is_empty());
        assert!(snap.view.future_planned.is_empty());
        assert!(snap.view.days.iter().all(|b| b.planned_items.is_empty()));
        assert!(snap.view.days.iter().all(|b| b.planned_count == 0));

        // Due task remains visible without `has_planned` marker.
        assert_eq!(snap.view.days[0].items.len(), 1);
        assert_eq!(snap.view.days[0].items[0].task.task.id, both.id);
        assert!(!snap.view.days[0].items[0].has_planned);
    }

    #[test]
    fn opt26_mini_calendar_grid_range_covers_full_month_and_adjacent_days() {
        use super::{MINI_CALENDAR_GRID_DAYS, mini_calendar_grid_dates, mini_calendar_grid_range};
        use chrono::Datelike;
        use chrono::Weekday;

        // Dec 2026 starts on Tuesday -> Monday-first grid starts on 2026-11-30 and ends on 2027-01-10.
        let (start, end) = mini_calendar_grid_range(2026, 12);
        assert_eq!(start, NaiveDate::from_ymd_opt(2026, 11, 30).unwrap());
        assert_eq!(start.weekday(), Weekday::Mon);
        assert_eq!(end, NaiveDate::from_ymd_opt(2027, 1, 10).unwrap());
        assert_eq!(end.weekday(), Weekday::Sun);

        let dates = mini_calendar_grid_dates(2026, 12);
        assert_eq!(dates.len(), MINI_CALENDAR_GRID_DAYS);
        assert_eq!(dates[0], start);
        assert_eq!(*dates.last().unwrap(), end);

        // Leap-year February 2028 (Feb 1 is Tuesday, 29 days).
        let feb_dates = mini_calendar_grid_dates(2028, 2);
        assert_eq!(feb_dates.len(), 42);
        assert!(feb_dates.contains(&NaiveDate::from_ymd_opt(2028, 2, 29).unwrap()));
        assert_eq!(feb_dates[0].weekday(), Weekday::Mon);
    }

    #[test]
    fn opt26_month_day_counts_captures_cross_month_overdue_due_planned_and_deferred() {
        let mut storage = Storage::open_in_memory().unwrap();
        let today = sample_today(); // 2026-12-04
        let now = today.and_hms_opt(10, 0, 0).unwrap();

        // Leading adjacent day in Dec 2026 grid: 2026-11-30 (overdue).
        storage
            .create_task(CreateTaskInput {
                title: "上月邻接日逾期".to_string(),
                due_at: Some(normalize_due_at("2026-11-30T18:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        // Today (2026-12-04): one due+planned, one deferred today.
        storage
            .create_task(CreateTaskInput {
                title: "今日截止且计划".to_string(),
                due_at: Some(normalize_due_at("2026-12-04T18:00").unwrap()),
                planned_at: Some(normalize_defer_at("2026-12-04T09:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();
        storage
            .create_task(CreateTaskInput {
                title: "今日推迟生效".to_string(),
                defer_at: Some(normalize_defer_at("2026-12-04T08:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        // Mid-month (2026-12-20): planned only.
        storage
            .create_task(CreateTaskInput {
                title: "月中计划".to_string(),
                planned_at: Some(normalize_defer_at("2026-12-20T09:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        // Trailing adjacent day in Dec 2026 grid (next year!): 2027-01-05 (due + deferred).
        storage
            .create_task(CreateTaskInput {
                title: "次年邻接日截止".to_string(),
                due_at: Some(normalize_due_at("2027-01-05T17:00").unwrap()),
                defer_at: Some(normalize_defer_at("2027-01-05T08:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        // Completed task on 2026-12-10 should be excluded under Remaining.
        let done = storage
            .create_task(CreateTaskInput {
                title: "已完成任务".to_string(),
                due_at: Some(normalize_due_at("2026-12-10T18:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();
        storage
            .set_task_status(done.id, TaskLifecycleStatus::Completed)
            .unwrap();

        let counts = storage
            .get_forecast_month_day_counts(
                2026,
                12,
                TaskViewFilter::Remaining,
                now,
                ForecastQueryOptions::default(),
            )
            .unwrap();

        assert_eq!(counts.year, 2026);
        assert_eq!(counts.month, 12);
        assert_eq!(counts.days.len(), 42);
        assert_eq!(counts.total_overdue_count, 1);
        assert_eq!(counts.today_due_count, 1);
        assert_eq!(counts.today_planned_count, 1);
        assert_eq!(counts.today_deferred_count, 1);
        assert_eq!(counts.total_future_count, 2); // 12-20 and 2027-01-05

        let nov30 = counts
            .counts_for(NaiveDate::from_ymd_opt(2026, 11, 30).unwrap())
            .unwrap();
        assert_eq!(nov30.overdue_count, 1);
        assert_eq!(nov30.due_count, 0);

        let dec04 = counts.counts_for(today).unwrap();
        assert_eq!(dec04.due_count, 1);
        assert_eq!(dec04.planned_count, 1);
        assert_eq!(dec04.deferred_count, 1);

        let dec10 = counts
            .counts_for(NaiveDate::from_ymd_opt(2026, 12, 10).unwrap())
            .unwrap();
        assert_eq!(dec10.due_count, 0);

        let dec20 = counts
            .counts_for(NaiveDate::from_ymd_opt(2026, 12, 20).unwrap())
            .unwrap();
        assert_eq!(dec20.planned_count, 1);
        assert!(!dec20.has_due_or_overdue());

        let jan05 = counts
            .counts_for(NaiveDate::from_ymd_opt(2027, 1, 5).unwrap())
            .unwrap();
        assert_eq!(jan05.due_count, 1);
        assert_eq!(jan05.deferred_count, 1);

        // Out-of-grid date returns None.
        assert!(
            counts
                .counts_for(NaiveDate::from_ymd_opt(2027, 2, 1).unwrap())
                .is_none()
        );
    }

    #[test]
    fn opt26_month_day_counts_scoped_respects_focus_projects() {
        use std::collections::HashSet;

        let mut storage = Storage::open_in_memory().unwrap();
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();

        let proj_work = storage
            .create_project(CreateProjectInput {
                title: "工作".to_string(),
                ..CreateProjectInput::default()
            })
            .unwrap();
        let proj_home = storage
            .create_project(CreateProjectInput {
                title: "生活".to_string(),
                ..CreateProjectInput::default()
            })
            .unwrap();

        storage
            .create_task(CreateTaskInput {
                title: "工作汇报".to_string(),
                project_id: Some(proj_work.id),
                due_at: Some(normalize_due_at("2026-12-12T18:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();
        storage
            .create_task(CreateTaskInput {
                title: "买菜".to_string(),
                project_id: Some(proj_home.id),
                due_at: Some(normalize_due_at("2026-12-12T18:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut allowed = HashSet::new();
        allowed.insert(proj_work.id);

        let scoped = storage
            .get_forecast_month_day_counts_scoped(
                2026,
                12,
                TaskViewFilter::Remaining,
                now,
                ForecastQueryOptions::default(),
                Some(&allowed),
            )
            .unwrap();
        let dec12 = scoped
            .counts_for(NaiveDate::from_ymd_opt(2026, 12, 12).unwrap())
            .unwrap();
        assert_eq!(dec12.due_count, 1);
    }

    #[test]
    fn opt26_anchor_date_queries_far_future_beyond_14_days_and_past_dates() {
        let mut storage = Storage::open_in_memory().unwrap();
        let today = sample_today(); // 2026-12-04
        let now = today.and_hms_opt(10, 0, 0).unwrap();
        let far_future = NaiveDate::from_ymd_opt(2027, 1, 15).unwrap(); // 42 days out
        let past_day = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();

        let far_due = storage
            .create_task(CreateTaskInput {
                title: "下月 15 号截止".to_string(),
                due_at: Some(normalize_due_at("2027-01-15T18:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let far_planned = storage
            .create_task(CreateTaskInput {
                title: "下月 15 号计划".to_string(),
                planned_at: Some(normalize_defer_at("2027-01-15T09:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let far_deferred = storage
            .create_task(CreateTaskInput {
                title: "下月 15 号推迟生效".to_string(),
                defer_at: Some(normalize_defer_at("2027-01-15T08:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let past_due = storage
            .create_task(CreateTaskInput {
                title: "12月1日逾期".to_string(),
                due_at: Some(normalize_due_at("2026-12-01T18:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        // Query far-future anchor beyond default 14-day horizon.
        let anchor_snap = storage
            .get_forecast_snapshot_at_anchor(
                today,
                far_future,
                14,
                TaskViewFilter::Remaining,
                now,
                ForecastQueryOptions::default(),
            )
            .unwrap();

        assert_eq!(anchor_snap.anchor_date, far_future);
        assert!(!anchor_snap.anchor_bucket.is_today);
        assert_eq!(anchor_snap.anchor_bucket.due_count, 1);
        assert_eq!(anchor_snap.anchor_bucket.deferred_count, 1);
        assert_eq!(anchor_snap.anchor_bucket.planned_count, 1);
        assert_eq!(anchor_snap.anchor_bucket.items.len(), 2);
        assert_eq!(anchor_snap.anchor_bucket.planned_items.len(), 1);
        assert!(anchor_snap.anchor_bucket.contains_task(far_due.id));
        assert!(anchor_snap.anchor_bucket.contains_task(far_planned.id));
        assert!(anchor_snap.anchor_bucket.contains_task(far_deferred.id));

        // Standard snapshot also remains intact.
        assert_eq!(anchor_snap.snapshot.view.days.len(), 14);
        assert_eq!(anchor_snap.snapshot.view.past_overdue.len(), 1);
        assert_eq!(
            anchor_snap.snapshot.view.past_overdue[0].task.task.id,
            past_due.id
        );

        // Query past date bucket directly.
        let past_bucket = storage
            .get_forecast_day_bucket(
                past_day,
                TaskViewFilter::Remaining,
                now,
                ForecastQueryOptions::default(),
            )
            .unwrap();
        assert_eq!(past_bucket.date, past_day);
        assert_eq!(past_bucket.due_count, 1);
        assert!(past_bucket.contains_task(past_due.id));
    }

    #[test]
    fn opt26_month_day_counts_from_settings_reads_persisted_planned_flag() {
        let mut storage = Storage::open_in_memory().unwrap();
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();

        storage
            .create_task(CreateTaskInput {
                title: "计划事项".to_string(),
                planned_at: Some(normalize_defer_at("2026-12-18T09:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        storage.set_forecast_show_planned(false).unwrap();
        let hidden = storage
            .get_forecast_month_day_counts_from_settings(2026, 12, TaskViewFilter::Remaining, now)
            .unwrap();
        assert_eq!(
            hidden
                .counts_for(NaiveDate::from_ymd_opt(2026, 12, 18).unwrap())
                .unwrap()
                .planned_count,
            0
        );

        storage.set_forecast_show_planned(true).unwrap();
        let visible = storage
            .get_forecast_month_day_counts_from_settings(2026, 12, TaskViewFilter::Remaining, now)
            .unwrap();
        assert_eq!(
            visible
                .counts_for(NaiveDate::from_ymd_opt(2026, 12, 18).unwrap())
                .unwrap()
                .planned_count,
            1
        );
    }
}
