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

use chrono::{NaiveDate, NaiveDateTime, TimeDelta};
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

/// Optional Forecast coordination filters for surfacing flexible tasks in Today (`OPT-15`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForecastQueryOptions {
    /// Optional Forecast Tag UUID whose active incomplete tasks are surfaced under Today.
    pub forecast_tag_id: Option<Uuid>,
    /// Whether effectively flagged incomplete tasks are surfaced under Today.
    pub include_flagged: bool,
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
/// deduplicated Forecast Tag / Flagged coordination list (`OPT-15`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForecastSnapshot {
    /// Standard chronological Forecast buckets (`past_overdue`, `days`, `future`).
    pub view: ForecastView,
    /// Configured Forecast Tag UUID applied to this snapshot (if any).
    pub forecast_tag_id: Option<Uuid>,
    /// Whether effectively flagged tasks were included in `today_focus_items`.
    pub include_flagged: bool,
    /// Deduplicated incomplete, non-on-hold tasks matched by `forecast_tag_id` and/or
    /// `include_flagged` that are not already present in `past_overdue` or Today's regular bucket.
    pub today_focus_items: Vec<ForecastFocusItem>,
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

    /// Loads both Forecast Tag and Flagged options from persisted workspace settings (`OPT-15`).
    pub fn get_forecast_query_options(&self) -> CoreResult<ForecastQueryOptions> {
        Ok(ForecastQueryOptions {
            forecast_tag_id: self.get_forecast_tag_id()?,
            include_flagged: self.get_forecast_show_flagged()?,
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
                items: Vec::new(),
            });
        }

        let horizon_end = days.last().and_then(|b| b.date.succ_opt()).unwrap_or(today);

        let all_views = evaluate_all_active_workspace_tasks(&self.conn, now_local)?;

        let mut past_overdue: Vec<ForecastItem> = Vec::new();
        let mut future: Vec<ForecastItem> = Vec::new();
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
            let closed = view.is_effectively_closed();

            // Determine where `due` lands (if present).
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

            let placed_in_today_or_overdue =
                matches!(
                    due_placement,
                    DuePlacement::PastOverdue | DuePlacement::DayIndex(0)
                ) || matches!(defer_placement, DeferPlacement::DayIndex(0));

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

            if due.is_none() && defer.is_none() {
                continue;
            }

            // Check same-day coalescing when both `due` and `defer` fall on the exact same date.
            match (due_placement, defer_placement) {
                (DuePlacement::DayIndex(due_idx), DeferPlacement::DayIndex(defer_idx))
                    if due_idx == defer_idx =>
                {
                    let due_dt = due.expect("due present");
                    let bucket = &mut days[due_idx];
                    bucket.due_count += 1;
                    bucket.deferred_count += 1;
                    bucket.items.push(ForecastItem {
                        task: view,
                        kind: ForecastEntryKind::DeferredAndDue,
                        bucket_time: due_dt,
                    });
                }
                (DuePlacement::Future, DeferPlacement::Future)
                    if due.as_ref().map(|d| d.date()) == defer.as_ref().map(|d| d.date()) =>
                {
                    let due_dt = due.expect("due present");
                    future.push(ForecastItem {
                        task: view,
                        kind: ForecastEntryKind::DeferredAndDue,
                        bucket_time: due_dt,
                    });
                }
                (due_p, defer_p) => {
                    match due_p {
                        DuePlacement::PastOverdue => {
                            let due_dt = due.expect("due present");
                            past_overdue.push(ForecastItem {
                                task: view.clone(),
                                kind: ForecastEntryKind::Due,
                                bucket_time: due_dt,
                            });
                        }
                        DuePlacement::DayIndex(idx) => {
                            let due_dt = due.expect("due present");
                            let bucket = &mut days[idx];
                            bucket.due_count += 1;
                            bucket.items.push(ForecastItem {
                                task: view.clone(),
                                kind: ForecastEntryKind::Due,
                                bucket_time: due_dt,
                            });
                        }
                        DuePlacement::Future => {
                            let due_dt = due.expect("due present");
                            future.push(ForecastItem {
                                task: view.clone(),
                                kind: ForecastEntryKind::Due,
                                bucket_time: due_dt,
                            });
                        }
                        DuePlacement::None => {}
                    }

                    match defer_p {
                        DeferPlacement::DayIndex(idx) => {
                            let defer_dt = defer.expect("defer present");
                            let bucket = &mut days[idx];
                            bucket.deferred_count += 1;
                            bucket.items.push(ForecastItem {
                                task: view,
                                kind: ForecastEntryKind::DeferredAvailable,
                                bucket_time: defer_dt,
                            });
                        }
                        DeferPlacement::Future => {
                            let defer_dt = defer.expect("defer present");
                            future.push(ForecastItem {
                                task: view,
                                kind: ForecastEntryKind::DeferredAvailable,
                                bucket_time: defer_dt,
                            });
                        }
                        DeferPlacement::None => {}
                    }
                }
            }
        }

        sort_forecast_items(&mut past_overdue);
        for bucket in &mut days {
            sort_forecast_items(&mut bucket.items);
        }
        sort_forecast_items(&mut future);
        sort_focus_items(&mut today_focus_items);

        Ok(ForecastSnapshot {
            view: ForecastView {
                today,
                horizon_days,
                past_overdue,
                days,
                future,
            },
            forecast_tag_id: options.forecast_tag_id,
            include_flagged: options.include_flagged,
            today_focus_items,
        })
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
}
