//! Forecast view query engine (`F-51`).
//!
//! Single-pass batch evaluation grouping scheduled tasks into:
//! - `past_overdue`: non-closed tasks whose `effective_due_at < now_local`
//! - `days`: consecutive calendar buckets `[today, today + horizon_days)` with
//!   explicit `due_count`, `deferred_count`, and coalesced dual-date items (`DeferredAndDue`)
//! - `future`: scheduled items falling on or after `today + horizon_days`

use chrono::{NaiveDate, NaiveDateTime, TimeDelta};

use crate::domain::{
    ForecastDayBucket, ForecastEntryKind, ForecastItem, ForecastView, TaskViewFilter,
};
use crate::error::CoreResult;
use crate::storage::Storage;
use crate::storage::tasks::evaluate_all_active_workspace_tasks;

impl Storage {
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
            if due.is_none() && defer.is_none() {
                continue;
            }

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

        Ok(ForecastView {
            today,
            horizon_days,
            past_overdue,
            days,
            future,
        })
    }
}

fn kind_sort_rank(kind: ForecastEntryKind) -> u8 {
    match kind {
        ForecastEntryKind::Due => 0,
        ForecastEntryKind::DeferredAndDue => 1,
        ForecastEntryKind::DeferredAvailable => 2,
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
