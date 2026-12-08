//! Per-task rule matching. Callers must validate the rule first (depth bounds the recursion).

use chrono::{NaiveDate, TimeZone};

use super::PerspectiveContext;
use super::rule::{
    DateCondition, EstimateCondition, PerspectiveRule, ProjectCondition, StatusCondition,
    TagCondition, TaskDateField, parse_ymd,
};
use crate::domain::models::{TaskItemView, TaskLifecycleStatus};
use crate::domain::state::{TaskAvailability, TaskUrgency};
use crate::domain::time::{FloatingLocalDateTime, UtcTimestamp};

/// Evaluates validated rules against task views for one fixed context snapshot.
pub(super) struct Evaluator<'c, Tz: TimeZone> {
    ctx: &'c PerspectiveContext<Tz>,
    today: NaiveDate,
}

impl<'c, Tz: TimeZone> Evaluator<'c, Tz> {
    pub(super) fn new(ctx: &'c PerspectiveContext<Tz>) -> Self {
        Self {
            ctx,
            today: ctx.now_local.date(),
        }
    }

    pub(super) fn matches(&self, rule: &PerspectiveRule, view: &TaskItemView) -> bool {
        match rule {
            PerspectiveRule::All(children) => children.iter().all(|c| self.matches(c, view)),
            PerspectiveRule::Any(children) => children.iter().any(|c| self.matches(c, view)),
            PerspectiveRule::Not(child) => !self.matches(child, view),
            PerspectiveRule::Status(status) => status_matches(*status, view),
            PerspectiveRule::Tags(condition) => tags_match(condition, view),
            PerspectiveRule::Project(condition) => project_matches(condition, view),
            PerspectiveRule::Flagged(flagged) => view.effective.effective_flagged == *flagged,
            PerspectiveRule::Estimate(condition) => {
                estimate_matches(*condition, view.task.estimated_minutes)
            }
            PerspectiveRule::Date { field, condition } => {
                self.date_matches(*field, *condition, view)
            }
        }
    }

    fn date_matches(
        &self,
        field: TaskDateField,
        condition: DateCondition,
        view: &TaskItemView,
    ) -> bool {
        // Instant conditions reuse the app's urgency computation so a perspective can never
        // disagree with the red/orange highlights shown in every other list.
        match condition {
            DateCondition::Overdue => {
                return field == TaskDateField::Due
                    && view.urgency_with_threshold(self.ctx.now_local, 0) == TaskUrgency::Overdue;
            }
            DateCondition::DueSoon => {
                return field == TaskDateField::Due
                    && view.urgency_with_threshold(self.ctx.now_local, self.ctx.due_soon_days)
                        == TaskUrgency::DueSoon;
            }
            _ => {}
        }

        let Some(date) = self.local_date(field, view) else {
            return condition == DateCondition::Missing;
        };
        match condition {
            DateCondition::Exists => true,
            DateCondition::Missing => false,
            DateCondition::Before(bound) => date < bound,
            DateCondition::On(bound) => date == bound,
            DateCondition::After(bound) => date > bound,
            DateCondition::Between { start, end } => start <= date && date <= end,
            DateCondition::Today => date == self.today,
            DateCondition::NextDays(days) => {
                // Day differences never overflow, unlike `today + N` near the calendar's end.
                let ahead = date.signed_duration_since(self.today).num_days();
                (0..=i64::from(days)).contains(&ahead)
            }
            DateCondition::LastDays(days) => {
                let behind = self.today.signed_duration_since(date).num_days();
                (0..=i64::from(days)).contains(&behind)
            }
            DateCondition::Overdue | DateCondition::DueSoon => false,
        }
    }

    /// Local calendar date of `field`: floating schedule values keep their own wall-clock date,
    /// UTC audit timestamps are converted into the context time zone first.
    fn local_date(&self, field: TaskDateField, view: &TaskItemView) -> Option<NaiveDate> {
        match field {
            TaskDateField::Due => view.effective.effective_due_at.as_ref().map(floating_date),
            TaskDateField::Planned => view
                .effective
                .effective_planned_at
                .as_ref()
                .map(floating_date),
            TaskDateField::Defer => view
                .effective
                .effective_defer_at
                .as_ref()
                .map(floating_date),
            TaskDateField::Completed => view.task.completed_at.as_ref().map(|ts| self.utc_date(ts)),
            TaskDateField::Created => Some(self.utc_date(&view.task.created_at)),
            TaskDateField::Modified => Some(self.utc_date(&view.task.modified_at)),
        }
    }

    fn utc_date(&self, timestamp: &UtcTimestamp) -> NaiveDate {
        timestamp
            .to_datetime()
            .with_timezone(&self.ctx.time_zone)
            .date_naive()
    }
}

/// Calendar date of a floating local value, read straight from its canonical `YYYY-MM-DD`
/// prefix (much cheaper than a full date-time parse when scanning thousands of tasks).
pub(super) fn floating_date(value: &FloatingLocalDateTime) -> NaiveDate {
    parse_ymd(value.date_part()).unwrap_or_else(|| value.date())
}

fn status_matches(status: StatusCondition, view: &TaskItemView) -> bool {
    match status {
        StatusCondition::Available => view.availability == TaskAvailability::Available,
        StatusCondition::NextAction => {
            view.availability == TaskAvailability::Available && view.is_next_action
        }
        StatusCondition::Blocked => view.availability == TaskAvailability::Blocked,
        StatusCondition::Remaining => !view.is_effectively_closed(),
        StatusCondition::Completed => {
            view.task.lifecycle_status() == TaskLifecycleStatus::Completed
        }
        StatusCondition::Dropped => view.task.lifecycle_status() == TaskLifecycleStatus::Dropped,
    }
}

fn tags_match(condition: &TagCondition, view: &TaskItemView) -> bool {
    let has = |id: &uuid::Uuid| view.tags.iter().any(|tag| tag.id == *id);
    match condition {
        TagCondition::AnyOf(ids) => ids.iter().any(has),
        TagCondition::AllOf(ids) => ids.iter().all(has),
        TagCondition::NoneOf(ids) => !ids.iter().any(has),
        TagCondition::Untagged => view.tags.is_empty(),
    }
}

fn project_matches(condition: &ProjectCondition, view: &TaskItemView) -> bool {
    match condition {
        ProjectCondition::AnyOf(ids) => view
            .task
            .project_id
            .is_some_and(|project_id| ids.contains(&project_id)),
        ProjectCondition::Inbox => view.task.project_id.is_none(),
    }
}

fn estimate_matches(condition: EstimateCondition, estimate: Option<u32>) -> bool {
    match (condition, estimate) {
        (EstimateCondition::Missing, estimate) => estimate.is_none(),
        (_, None) => false,
        (EstimateCondition::AtMost(limit), Some(minutes)) => minutes <= limit,
        (EstimateCondition::AtLeast(limit), Some(minutes)) => minutes >= limit,
        (EstimateCondition::Between { min, max }, Some(minutes)) => {
            min <= minutes && minutes <= max
        }
    }
}
