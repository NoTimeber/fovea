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

use serde::{Deserialize, Serialize};

use crate::domain::time::FloatingLocalDateTime;

/// Effective attributes resolved along `Project -> Ancestor Tasks -> Task`.
///
/// Rules (per specification):
/// - `effective_defer_at`: latest non-empty `defer_at` along the chain.
/// - `effective_due_at`: earliest non-empty `due_at` along the chain.
/// - `effective_flagged`: logical OR of `flagged` along the chain, while distinguishing
///   whether the flag originates from the task itself (`own_flagged`) or an ancestor/project
///   (`inherited_flagged`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectiveTaskAttributes {
    pub effective_defer_at: Option<FloatingLocalDateTime>,
    pub effective_due_at: Option<FloatingLocalDateTime>,
    pub own_flagged: bool,
    pub inherited_flagged: bool,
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
    /// parent/project attribute sources.
    pub fn resolve<'a>(
        own: InheritableAttributes<'a>,
        ancestors: impl IntoIterator<Item = InheritableAttributes<'a>>,
    ) -> Self {
        let mut effective_defer_at = own.defer_at.cloned();
        let mut effective_due_at = own.due_at.cloned();
        let mut inherited_flagged = false;

        for ancestor in ancestors {
            if let Some(defer) = ancestor.defer_at {
                effective_defer_at = match effective_defer_at {
                    Some(current) if current >= *defer => Some(current),
                    _ => Some(defer.clone()),
                };
            }
            if let Some(due) = ancestor.due_at {
                effective_due_at = match effective_due_at {
                    Some(current) if current <= *due => Some(current),
                    _ => Some(due.clone()),
                };
            }
            if ancestor.flagged {
                inherited_flagged = true;
            }
        }

        Self {
            effective_defer_at,
            effective_due_at,
            own_flagged: own.flagged,
            inherited_flagged,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::{OrderMode, ProjectStatus, ProjectType, Task};
    use crate::domain::time::{normalize_defer_at, normalize_due_at, UtcTimestamp};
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
                own_flagged: true,
                inherited_flagged: false,
                effective_flagged: true,
            },
        };
        let state_json = serde_json::to_value(&state).unwrap();
        assert_eq!(state_json["availability"], "available");
        assert_eq!(state_json["isNext"], true);
        assert_eq!(state_json["urgency"], "due_soon");
        assert_eq!(state_json["effective"]["effectiveFlagged"], true);
    }
}

