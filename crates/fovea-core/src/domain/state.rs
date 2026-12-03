//! Orthogonal task state and inherited attribute types for Fovea.
//!
//! Task states are never persisted directly; they are computed dynamically along three
//! orthogonal dimensions:
//! 1. **Availability** ([`TaskAvailability`]): mutually exclusive (`available`, `blocked`,
//!    `completed`, `dropped`).
//! 2. **Next action** (`is_next`): overlaid on `available` tasks.
//! 3. **Time urgency** ([`TaskUrgency`]): independent overlay (`none`, `due_soon`, `overdue`).
//!
//! `v0.1` uses effective due/flag inheritance from projects; full defer inheritance,
//! action-group propagation, and availability/next-action rules activate in `v0.2`.

use chrono::{NaiveDateTime, TimeDelta};
use serde::{Deserialize, Serialize};

use crate::domain::models::{ProjectStatus, TaskLifecycleStatus};
use crate::domain::time::FloatingLocalDateTime;

/// Default threshold in days (2 days = 48 hours) for the [`TaskUrgency::DueSoon`] window
/// per requirements spec F-41 / F-80.
pub const DEFAULT_DUE_SOON_DAYS: u32 = 2;

/// Origin of an inherited task attribute (`ParentTask` vs `Project`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InheritanceSource {
    /// Inherited from a non-deleted ancestor task along `parent_task_id`.
    ParentTask,
    /// Inherited from the non-deleted owning project (`project_id`).
    Project,
}

/// Effective attributes resolved along `Project -> Ancestor Tasks -> Task`.
///
/// Rules (per specification):
/// - `effective_defer_at`: latest non-empty `defer_at` along the chain.
/// - `effective_due_at`: earliest non-empty `due_at` along the chain.
/// - `due_inherited`: `true` when `effective_due_at` is strictly determined by an ancestor task
///   or project rather than the task's own `due_at`.
/// - `effective_flagged`: logical OR of `flagged` across the task itself, any non-deleted
///   ancestor task, and the non-deleted owning project (requirements spec line 113), while
///   distinguishing whether the flag originates from the task itself (`own_flagged`) or an
///   ancestor task / project (`inherited_flagged`, `flag_inheritance_source`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectiveTaskAttributes {
    pub effective_defer_at: Option<FloatingLocalDateTime>,
    pub effective_due_at: Option<FloatingLocalDateTime>,
    #[serde(default)]
    pub due_inherited: bool,
    #[serde(default)]
    pub defer_inheritance_source: Option<InheritanceSource>,
    #[serde(default)]
    pub due_inheritance_source: Option<InheritanceSource>,
    pub own_flagged: bool,
    pub inherited_flagged: bool,
    #[serde(default)]
    pub flag_inheritance_source: Option<InheritanceSource>,
    pub effective_flagged: bool,
}

/// Source attributes from a project or ancestor task that propagate downward.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InheritableAttributes<'a> {
    pub defer_at: Option<&'a FloatingLocalDateTime>,
    pub due_at: Option<&'a FloatingLocalDateTime>,
    pub flagged: bool,
}

impl EffectiveTaskAttributes {
    /// Resolves effective schedule and flag attributes for a task given zero or more
    /// untyped parent/project attribute sources.
    pub fn resolve<'a>(
        own: InheritableAttributes<'a>,
        ancestors: impl IntoIterator<Item = InheritableAttributes<'a>>,
    ) -> Self {
        let mut effective_defer_at = own.defer_at.cloned();
        let mut effective_due_at = own.due_at.cloned();
        let mut due_inherited = false;
        let mut inherited_flagged = false;

        for ancestor in ancestors {
            if let Some(defer) = ancestor.defer_at {
                effective_defer_at = match effective_defer_at {
                    Some(current) if current >= *defer => Some(current),
                    _ => Some(defer.clone()),
                };
            }
            if let Some(due) = ancestor.due_at {
                let ancestor_is_stricter = match &effective_due_at {
                    Some(current) => *due < *current,
                    None => true,
                };
                if ancestor_is_stricter {
                    effective_due_at = Some(due.clone());
                    due_inherited = true;
                }
            }
            if ancestor.flagged {
                inherited_flagged = true;
            }
        }

        Self {
            effective_defer_at,
            effective_due_at,
            due_inherited,
            defer_inheritance_source: None,
            due_inheritance_source: None,
            own_flagged: own.flagged,
            inherited_flagged,
            flag_inheritance_source: None,
            effective_flagged: own.flagged || inherited_flagged,
        }
    }

    /// Resolves effective schedule and flag attributes while recording whether each inherited
    /// attribute originates from an ancestor task ([`InheritanceSource::ParentTask`]) or from the
    /// owning project ([`InheritanceSource::Project`]).
    ///
    /// When both an ancestor task and the owning project supply a flag (or tie on the winning
    /// effective schedule), [`InheritanceSource::ParentTask`] takes precedence because the
    /// ancestor task is closer to the task in the hierarchy.
    pub fn resolve_with_sources<'a>(
        own: InheritableAttributes<'a>,
        project: Option<InheritableAttributes<'a>>,
        ancestor_tasks: impl IntoIterator<Item = InheritableAttributes<'a>>,
    ) -> Self {
        let mut effective_defer_at = own.defer_at.cloned();
        let mut defer_inheritance_source: Option<InheritanceSource> = None;
        let mut effective_due_at = own.due_at.cloned();
        let mut due_inherited = false;
        let mut due_inheritance_source: Option<InheritanceSource> = None;
        let mut ancestor_flagged = false;
        let mut project_flagged = false;

        // Evaluate ancestor tasks first so ties prefer the closer parent-task source over project.
        for anc in ancestor_tasks {
            if let Some(defer) = anc.defer_at {
                let anc_is_later = match &effective_defer_at {
                    Some(current) => *defer > *current,
                    None => true,
                };
                if anc_is_later {
                    effective_defer_at = Some(defer.clone());
                    defer_inheritance_source = Some(InheritanceSource::ParentTask);
                }
            }
            if let Some(due) = anc.due_at {
                let anc_is_earlier = match &effective_due_at {
                    Some(current) => *due < *current,
                    None => true,
                };
                if anc_is_earlier {
                    effective_due_at = Some(due.clone());
                    due_inherited = true;
                    due_inheritance_source = Some(InheritanceSource::ParentTask);
                }
            }
            if anc.flagged {
                ancestor_flagged = true;
            }
        }

        if let Some(proj) = project {
            if let Some(defer) = proj.defer_at {
                let proj_is_later = match &effective_defer_at {
                    Some(current) => *defer > *current,
                    None => true,
                };
                if proj_is_later {
                    effective_defer_at = Some(defer.clone());
                    defer_inheritance_source = Some(InheritanceSource::Project);
                }
            }
            if let Some(due) = proj.due_at {
                let proj_is_earlier = match &effective_due_at {
                    Some(current) => *due < *current,
                    None => true,
                };
                if proj_is_earlier {
                    effective_due_at = Some(due.clone());
                    due_inherited = true;
                    due_inheritance_source = Some(InheritanceSource::Project);
                }
            }
            if proj.flagged {
                project_flagged = true;
            }
        }

        let inherited_flagged = ancestor_flagged || project_flagged;
        let flag_inheritance_source = if ancestor_flagged {
            Some(InheritanceSource::ParentTask)
        } else if project_flagged {
            Some(InheritanceSource::Project)
        } else {
            None
        };

        Self {
            effective_defer_at,
            effective_due_at,
            due_inherited,
            defer_inheritance_source,
            due_inheritance_source,
            own_flagged: own.flagged,
            inherited_flagged,
            flag_inheritance_source,
            effective_flagged: own.flagged || inherited_flagged,
        }
    }
}

/// Mutually exclusive task availability dimension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskAvailability {
    /// Neither completed nor dropped, and not blocked by schedule, hierarchy, or order.
    #[default]
    Available,
    /// Blocked by future `effective_defer_at`, inactive project, terminated ancestor,
    /// preceding unfinished sibling in a sequential container, or active subtasks.
    Blocked,
    /// `completed_at` is set.
    Completed,
    /// `dropped_at` is set (mutually exclusive with `Completed`).
    Dropped,
}

/// Independent time urgency overlay derived from `effective_due_at`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskUrgency {
    #[default]
    None,
    /// Unfinished task whose `effective_due_at` falls within the configured due-soon window.
    DueSoon,
    /// Unfinished task whose `effective_due_at` is in the past (dropped tasks are never overdue).
    Overdue,
}

/// Combined orthogonal state computed for a single task.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputedTaskState {
    pub availability: TaskAvailability,
    pub is_next: bool,
    pub urgency: TaskUrgency,
    pub effective: EffectiveTaskAttributes,
}

/// Computes the orthogonal time urgency ([`TaskUrgency`]) for a task relative to `now_local`
/// and a configurable `due_soon_days` threshold (default: [`DEFAULT_DUE_SOON_DAYS`] = 2 days).
///
/// Exclusion rules (per requirements spec):
/// - If the task itself is `Completed` or `Dropped`, returns [`TaskUrgency::None`].
/// - If the owning project is `Completed` or `Dropped`, returns [`TaskUrgency::None`].
/// - If any ancestor task is `Completed` or `Dropped`, returns [`TaskUrgency::None`].
/// - Otherwise:
///   - `effective_due_at < now_local` => [`TaskUrgency::Overdue`]
///   - `now_local <= effective_due_at <= now_local + due_soon_days` (when `due_soon_days > 0`) => [`TaskUrgency::DueSoon`]
///   - otherwise => [`TaskUrgency::None`]
pub fn compute_task_urgency(
    task_status: TaskLifecycleStatus,
    project_status: Option<ProjectStatus>,
    has_closed_ancestor: bool,
    effective_due_at: Option<&FloatingLocalDateTime>,
    now_local: NaiveDateTime,
    due_soon_days: u32,
) -> TaskUrgency {
    if task_status.is_closed()
        || project_status.is_some_and(ProjectStatus::is_closed)
        || has_closed_ancestor
    {
        return TaskUrgency::None;
    }

    let Some(due) = effective_due_at else {
        return TaskUrgency::None;
    };

    let due_naive = due.to_naive();
    if due_naive < now_local {
        return TaskUrgency::Overdue;
    }

    if is_within_due_soon_window(due_naive, now_local, due_soon_days) {
        return TaskUrgency::DueSoon;
    }

    TaskUrgency::None
}

/// Computes the orthogonal time urgency ([`TaskUrgency`]) for a project relative to `now_local`
/// and a configurable `due_soon_days` threshold (default: [`DEFAULT_DUE_SOON_DAYS`] = 2 days).
///
/// Completed and dropped projects always return [`TaskUrgency::None`].
pub fn compute_project_urgency(
    project_status: ProjectStatus,
    due_at: Option<&FloatingLocalDateTime>,
    now_local: NaiveDateTime,
    due_soon_days: u32,
) -> TaskUrgency {
    if project_status.is_closed() {
        return TaskUrgency::None;
    }

    let Some(due) = due_at else {
        return TaskUrgency::None;
    };

    let due_naive = due.to_naive();
    if due_naive < now_local {
        return TaskUrgency::Overdue;
    }

    if is_within_due_soon_window(due_naive, now_local, due_soon_days) {
        return TaskUrgency::DueSoon;
    }

    TaskUrgency::None
}

/// Returns whether a non-overdue `due_naive` (`due_naive >= now_local`) falls within
/// `due_soon_days` days of `now_local`, saturating at [`NaiveDateTime::MAX`] so arbitrarily
/// large thresholds (such as `u32::MAX`) never overflow and drop highlights.
fn is_within_due_soon_window(
    due_naive: NaiveDateTime,
    now_local: NaiveDateTime,
    due_soon_days: u32,
) -> bool {
    if due_soon_days == 0 {
        return false;
    }
    let window_end = TimeDelta::try_days(i64::from(due_soon_days))
        .and_then(|delta| now_local.checked_add_signed(delta))
        .unwrap_or(NaiveDateTime::MAX);
    due_naive <= window_end
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::{OrderMode, ProjectStatus, ProjectType, Task};
    use crate::domain::time::{UtcTimestamp, normalize_defer_at, normalize_due_at};
    use uuid::Uuid;

    #[test]
    fn effective_attributes_inherit_latest_defer_earliest_due_and_or_flagged() {
        let proj_defer = normalize_defer_at("2026-12-10").unwrap();
        let proj_due = normalize_due_at("2026-12-15").unwrap();
        let task_defer = normalize_defer_at("2026-12-05").unwrap();
        let task_due = normalize_due_at("2026-12-20").unwrap();

        let effective = EffectiveTaskAttributes::resolve(
            InheritableAttributes {
                defer_at: Some(&task_defer),
                due_at: Some(&task_due),
                flagged: false,
            },
            [InheritableAttributes {
                defer_at: Some(&proj_defer),
                due_at: Some(&proj_due),
                flagged: true,
            }],
        );

        assert_eq!(effective.effective_defer_at, Some(proj_defer));
        assert_eq!(effective.effective_due_at, Some(proj_due));
        assert!(!effective.own_flagged);
        assert!(effective.inherited_flagged);
        assert!(effective.effective_flagged);
    }

    #[test]
    fn effective_attributes_resolve_multi_level_project_ancestors_and_mixed_none_values() {
        // Chain: Project -> Grandparent Task -> Parent Task -> Subtask
        let project_defer = normalize_defer_at("2026-12-05").unwrap();
        let project_due = normalize_due_at("2026-12-20").unwrap();
        let grandparent_due = normalize_due_at("2026-12-12T18:00").unwrap();
        let parent_defer = normalize_defer_at("2026-12-08T09:30").unwrap();
        let subtask_due = normalize_due_at("2026-12-15").unwrap();

        let effective = EffectiveTaskAttributes::resolve(
            InheritableAttributes {
                defer_at: None,
                due_at: Some(&subtask_due),
                flagged: false,
            },
            [
                // Project
                InheritableAttributes {
                    defer_at: Some(&project_defer),
                    due_at: Some(&project_due),
                    flagged: false,
                },
                // Grandparent Task (defer_at = None, earliest due_at, flagged = true)
                InheritableAttributes {
                    defer_at: None,
                    due_at: Some(&grandparent_due),
                    flagged: true,
                },
                // Parent Task (latest defer_at, due_at = None)
                InheritableAttributes {
                    defer_at: Some(&parent_defer),
                    due_at: None,
                    flagged: false,
                },
            ],
        );

        assert_eq!(effective.effective_defer_at, Some(parent_defer));
        assert_eq!(effective.effective_due_at, Some(grandparent_due));
        assert!(!effective.own_flagged);
        assert!(effective.inherited_flagged);
        assert!(effective.effective_flagged);

        // Subtask with all-None ancestors retains its own schedule; all-None chain resolves to None.
        let own_only = EffectiveTaskAttributes::resolve(
            InheritableAttributes {
                defer_at: None,
                due_at: Some(&subtask_due),
                flagged: false,
            },
            [
                InheritableAttributes::default(),
                InheritableAttributes::default(),
            ],
        );
        assert_eq!(own_only.effective_defer_at, None);
        assert_eq!(own_only.effective_due_at, Some(subtask_due));

        let empty_chain = EffectiveTaskAttributes::resolve(
            InheritableAttributes::default(),
            [
                InheritableAttributes::default(),
                InheritableAttributes::default(),
                InheritableAttributes::default(),
            ],
        );
        assert_eq!(empty_chain.effective_defer_at, None);
        assert_eq!(empty_chain.effective_due_at, None);
        assert!(!empty_chain.own_flagged);
        assert!(!empty_chain.inherited_flagged);
        assert!(!empty_chain.effective_flagged);
    }

    #[test]
    fn effective_attributes_distinguish_all_flag_inheritance_combinations() {
        let project_defer = normalize_defer_at("2026-12-01").unwrap();
        let subtask_defer = normalize_defer_at("2026-12-10").unwrap();
        let subtask_due = normalize_due_at("2026-12-11").unwrap();

        // 1. Neither subtask nor any ancestor flagged
        let none_flagged = EffectiveTaskAttributes::resolve(
            InheritableAttributes {
                defer_at: Some(&subtask_defer),
                due_at: Some(&subtask_due),
                flagged: false,
            },
            [
                InheritableAttributes {
                    defer_at: Some(&project_defer),
                    due_at: None,
                    flagged: false,
                },
                InheritableAttributes::default(),
            ],
        );
        assert_eq!(none_flagged.effective_defer_at, Some(subtask_defer.clone()));
        assert_eq!(none_flagged.effective_due_at, Some(subtask_due.clone()));
        assert!(!none_flagged.own_flagged);
        assert!(!none_flagged.inherited_flagged);
        assert!(!none_flagged.effective_flagged);

        // 2. Only subtask itself flagged (project & parent tasks unflagged)
        let own_only = EffectiveTaskAttributes::resolve(
            InheritableAttributes {
                defer_at: None,
                due_at: None,
                flagged: true,
            },
            [
                InheritableAttributes::default(),
                InheritableAttributes::default(),
            ],
        );
        assert!(own_only.own_flagged);
        assert!(!own_only.inherited_flagged);
        assert!(own_only.effective_flagged);

        // 3. Only project/ancestor flagged (subtask unflagged)
        let inherited_only = EffectiveTaskAttributes::resolve(
            InheritableAttributes {
                defer_at: None,
                due_at: None,
                flagged: false,
            },
            [
                InheritableAttributes {
                    defer_at: None,
                    due_at: None,
                    flagged: true,
                },
                InheritableAttributes::default(),
                InheritableAttributes::default(),
            ],
        );
        assert!(!inherited_only.own_flagged);
        assert!(inherited_only.inherited_flagged);
        assert!(inherited_only.effective_flagged);

        // 4. Both subtask and an ancestor flagged simultaneously
        let both_flagged = EffectiveTaskAttributes::resolve(
            InheritableAttributes {
                defer_at: Some(&subtask_defer),
                due_at: Some(&subtask_due),
                flagged: true,
            },
            [
                InheritableAttributes::default(),
                InheritableAttributes {
                    defer_at: None,
                    due_at: None,
                    flagged: true,
                },
            ],
        );
        assert!(both_flagged.own_flagged);
        assert!(both_flagged.inherited_flagged);
        assert!(both_flagged.effective_flagged);
    }

    #[test]
    fn domain_models_and_computed_state_serialize_camel_case_and_snake_enums() {
        let now = UtcTimestamp::parse("2026-12-03T06:30:00.000Z").unwrap();
        let task = Task {
            id: Uuid::new_v4(),
            title: "整理收件箱".to_string(),
            note: Some("每周五下午".to_string()),
            project_id: None,
            parent_task_id: None,
            order_mode: OrderMode::Sequential,
            sort_key: "a0".to_string(),
            defer_at: Some(normalize_defer_at("2026-12-03").unwrap()),
            due_at: Some(normalize_due_at("2026-12-05").unwrap()),
            flagged: true,
            estimated_minutes: Some(15),
            repeat_rule: None,
            completed_at: None,
            dropped_at: None,
            created_at: now.clone(),
            modified_at: now,
            deleted_at: None,
        };

        let task_json = serde_json::to_value(&task).unwrap();
        assert_eq!(task_json["orderMode"], "sequential");
        assert_eq!(task_json["deferAt"], "2026-12-03T00:00");
        assert_eq!(task_json["dueAt"], "2026-12-05T23:59");
        assert_eq!(task_json["estimatedMinutes"], 15);

        let roundtrip: Task = serde_json::from_value(task_json).unwrap();
        assert_eq!(roundtrip, task);

        assert_eq!(
            serde_json::to_value(ProjectType::SingleActions).unwrap(),
            "single_actions"
        );
        assert_eq!(
            serde_json::to_value(ProjectStatus::OnHold).unwrap(),
            "on_hold"
        );

        let state = ComputedTaskState {
            availability: TaskAvailability::Available,
            is_next: true,
            urgency: TaskUrgency::DueSoon,
            effective: EffectiveTaskAttributes {
                effective_defer_at: task.defer_at,
                effective_due_at: task.due_at,
                due_inherited: false,
                defer_inheritance_source: None,
                due_inheritance_source: None,
                own_flagged: true,
                inherited_flagged: false,
                flag_inheritance_source: None,
                effective_flagged: true,
            },
        };
        let state_json = serde_json::to_value(&state).unwrap();
        assert_eq!(state_json["availability"], "available");
        assert_eq!(state_json["isNext"], true);
        assert_eq!(state_json["urgency"], "due_soon");
        assert_eq!(state_json["effective"]["effectiveFlagged"], true);
        assert_eq!(state_json["effective"]["dueInherited"], false);
    }

    #[test]
    fn compute_task_urgency_enforces_closed_exclusions_and_due_soon_window() {
        let now = chrono::NaiveDate::from_ymd_opt(2026, 12, 3)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        let overdue_due = normalize_due_at("2026-12-03T09:59").unwrap();
        let exact_now_due = normalize_due_at("2026-12-03T10:00").unwrap();
        let due_within_2d = normalize_due_at("2026-12-05T10:00").unwrap();
        let due_after_2d = normalize_due_at("2026-12-05T10:01").unwrap();

        // Active task in active / on-hold / Inbox project: Overdue, DueSoon (<= 48h), None (> 48h).
        for proj_status in [
            None,
            Some(ProjectStatus::Active),
            Some(ProjectStatus::OnHold),
        ] {
            assert_eq!(
                compute_task_urgency(
                    TaskLifecycleStatus::Active,
                    proj_status,
                    false,
                    Some(&overdue_due),
                    now,
                    DEFAULT_DUE_SOON_DAYS,
                ),
                TaskUrgency::Overdue
            );
            assert_eq!(
                compute_task_urgency(
                    TaskLifecycleStatus::Active,
                    proj_status,
                    false,
                    Some(&exact_now_due),
                    now,
                    DEFAULT_DUE_SOON_DAYS,
                ),
                TaskUrgency::DueSoon
            );
            assert_eq!(
                compute_task_urgency(
                    TaskLifecycleStatus::Active,
                    proj_status,
                    false,
                    Some(&due_within_2d),
                    now,
                    DEFAULT_DUE_SOON_DAYS,
                ),
                TaskUrgency::DueSoon
            );
            assert_eq!(
                compute_task_urgency(
                    TaskLifecycleStatus::Active,
                    proj_status,
                    false,
                    Some(&due_after_2d),
                    now,
                    DEFAULT_DUE_SOON_DAYS,
                ),
                TaskUrgency::None
            );
            assert_eq!(
                compute_task_urgency(
                    TaskLifecycleStatus::Active,
                    proj_status,
                    false,
                    None,
                    now,
                    DEFAULT_DUE_SOON_DAYS,
                ),
                TaskUrgency::None
            );
        }

        // Closed task (Completed / Dropped) -> always None even if past due.
        for closed_task in [TaskLifecycleStatus::Completed, TaskLifecycleStatus::Dropped] {
            assert_eq!(
                compute_task_urgency(
                    closed_task,
                    Some(ProjectStatus::Active),
                    false,
                    Some(&overdue_due),
                    now,
                    DEFAULT_DUE_SOON_DAYS,
                ),
                TaskUrgency::None
            );
        }

        // Closed project (Completed / Dropped) -> always None for active child task.
        for closed_proj in [ProjectStatus::Completed, ProjectStatus::Dropped] {
            assert_eq!(
                compute_task_urgency(
                    TaskLifecycleStatus::Active,
                    Some(closed_proj),
                    false,
                    Some(&overdue_due),
                    now,
                    DEFAULT_DUE_SOON_DAYS,
                ),
                TaskUrgency::None
            );
            assert_eq!(
                compute_task_urgency(
                    TaskLifecycleStatus::Active,
                    Some(closed_proj),
                    false,
                    Some(&due_within_2d),
                    now,
                    DEFAULT_DUE_SOON_DAYS,
                ),
                TaskUrgency::None
            );
        }

        // Closed ancestor task -> always None.
        assert_eq!(
            compute_task_urgency(
                TaskLifecycleStatus::Active,
                Some(ProjectStatus::Active),
                true,
                Some(&overdue_due),
                now,
                DEFAULT_DUE_SOON_DAYS,
            ),
            TaskUrgency::None
        );

        // due_soon_days == 0 disables DueSoon while keeping Overdue.
        assert_eq!(
            compute_task_urgency(
                TaskLifecycleStatus::Active,
                None,
                false,
                Some(&due_within_2d),
                now,
                0,
            ),
            TaskUrgency::None
        );
        assert_eq!(
            compute_task_urgency(
                TaskLifecycleStatus::Active,
                None,
                false,
                Some(&overdue_due),
                now,
                0,
            ),
            TaskUrgency::Overdue
        );

        // Extremely large due_soon_days thresholds (up to u32::MAX) must saturate cleanly instead
        // of overflowing Chrono's date range and dropping DueSoon highlights.
        let far_future = normalize_due_at("2030-01-01").unwrap();
        assert_eq!(
            compute_task_urgency(
                TaskLifecycleStatus::Active,
                None,
                false,
                Some(&far_future),
                now,
                u32::MAX,
            ),
            TaskUrgency::DueSoon
        );
        assert_eq!(
            compute_project_urgency(ProjectStatus::Active, Some(&far_future), now, u32::MAX),
            TaskUrgency::DueSoon
        );
        assert_eq!(
            compute_task_urgency(
                TaskLifecycleStatus::Active,
                None,
                false,
                Some(&overdue_due),
                now,
                u32::MAX,
            ),
            TaskUrgency::Overdue
        );
        assert_eq!(
            compute_project_urgency(ProjectStatus::Completed, Some(&far_future), now, u32::MAX),
            TaskUrgency::None
        );
    }

    #[test]
    fn effective_attributes_track_due_inherited_accurately() {
        let earlier = normalize_due_at("2026-12-10").unwrap();
        let later = normalize_due_at("2026-12-20").unwrap();

        // Inherited when task has no own due_at.
        let from_proj_only = EffectiveTaskAttributes::resolve(
            InheritableAttributes::default(),
            [InheritableAttributes {
                due_at: Some(&earlier),
                ..Default::default()
            }],
        );
        assert_eq!(from_proj_only.effective_due_at, Some(earlier.clone()));
        assert!(from_proj_only.due_inherited);

        // Inherited when project due_at is strictly earlier than task own due_at.
        let proj_stricter = EffectiveTaskAttributes::resolve(
            InheritableAttributes {
                due_at: Some(&later),
                ..Default::default()
            },
            [InheritableAttributes {
                due_at: Some(&earlier),
                ..Default::default()
            }],
        );
        assert_eq!(proj_stricter.effective_due_at, Some(earlier.clone()));
        assert!(proj_stricter.due_inherited);

        // Not inherited when task own due_at is earlier or equal.
        let own_earlier = EffectiveTaskAttributes::resolve(
            InheritableAttributes {
                due_at: Some(&earlier),
                ..Default::default()
            },
            [InheritableAttributes {
                due_at: Some(&later),
                ..Default::default()
            }],
        );
        assert_eq!(own_earlier.effective_due_at, Some(earlier.clone()));
        assert!(!own_earlier.due_inherited);

        let equal_due = EffectiveTaskAttributes::resolve(
            InheritableAttributes {
                due_at: Some(&earlier),
                ..Default::default()
            },
            [InheritableAttributes {
                due_at: Some(&earlier),
                ..Default::default()
            }],
        );
        assert_eq!(equal_due.effective_due_at, Some(earlier));
        assert!(!equal_due.due_inherited);
    }
}
