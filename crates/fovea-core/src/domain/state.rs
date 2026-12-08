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

use std::collections::{HashMap, HashSet};

use chrono::{NaiveDateTime, TimeDelta};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::models::{OrderMode, ProjectStatus, ProjectType, TaskLifecycleStatus};
use crate::domain::time::{FloatingLocalDateTime, UtcTimestamp};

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
/// - `effective_planned_at`: nearest non-empty `planned_at` along `Task -> Ancestor Tasks -> Project`
///   (task's own `planned_at` wins, otherwise inherited from the closest ancestor task or owning
///   project; never triggers overdue urgency or blocks availability, `OPT-17`).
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
    #[serde(default)]
    pub effective_planned_at: Option<FloatingLocalDateTime>,
    pub effective_due_at: Option<FloatingLocalDateTime>,
    #[serde(default)]
    pub due_inherited: bool,
    #[serde(default)]
    pub defer_inheritance_source: Option<InheritanceSource>,
    #[serde(default)]
    pub planned_inheritance_source: Option<InheritanceSource>,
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
    pub planned_at: Option<&'a FloatingLocalDateTime>,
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
        let mut effective_planned_at = own.planned_at.cloned();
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
            if effective_planned_at.is_none()
                && let Some(planned) = ancestor.planned_at
            {
                effective_planned_at = Some(planned.clone());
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
            effective_planned_at,
            effective_due_at,
            due_inherited,
            defer_inheritance_source: None,
            planned_inheritance_source: None,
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
        let mut effective_planned_at = own.planned_at.cloned();
        let mut planned_inheritance_source: Option<InheritanceSource> = None;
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
            if effective_planned_at.is_none()
                && let Some(planned) = anc.planned_at
            {
                effective_planned_at = Some(planned.clone());
                planned_inheritance_source = Some(InheritanceSource::ParentTask);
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
            if effective_planned_at.is_none()
                && let Some(planned) = proj.planned_at
            {
                effective_planned_at = Some(planned.clone());
                planned_inheritance_source = Some(InheritanceSource::Project);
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
            effective_planned_at,
            effective_due_at,
            due_inherited,
            defer_inheritance_source,
            planned_inheritance_source,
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
    /// Blocked by future `effective_defer_at`, inactive project, on-hold tag, terminated ancestor,
    /// preceding unfinished sibling in a sequential container, or active subtasks.
    Blocked,
    /// `completed_at` is set.
    Completed,
    /// `dropped_at` is set (mutually exclusive with `Completed`).
    Dropped,
}

impl TaskAvailability {
    pub const fn is_available(self) -> bool {
        matches!(self, Self::Available)
    }

    pub const fn is_blocked(self) -> bool {
        matches!(self, Self::Blocked)
    }

    pub const fn is_closed(self) -> bool {
        matches!(self, Self::Completed | Self::Dropped)
    }

    /// Returns `true` when the task is neither completed nor dropped (`Available` or `Blocked`).
    pub const fn is_remaining(self) -> bool {
        matches!(self, Self::Available | Self::Blocked)
    }
}

/// Specific primary reason why a task's [`TaskAvailability`] is [`TaskAvailability::Blocked`].
///
/// Ordered from strongest structural reason to innermost container reason so UI badges
/// always explain the root blocker clearly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockReason {
    /// Owning project is `Completed` or `Dropped`.
    ProjectClosed,
    /// An ancestor task is `Completed` or `Dropped`.
    AncestorClosed,
    /// Owning project is `OnHold`.
    ProjectOnHold,
    /// Task (or an ancestor task) is linked to an `OnHold` tag.
    TagOnHold,
    /// Effective defer date-time (`effective_defer_at`) is strictly after `now_local`.
    Deferred,
    /// Preceded by an earlier unfinished (neither completed nor dropped) sibling
    /// in a `Sequential` project or `Sequential` action group (or an ancestor is).
    SequentialOrder,
    /// Task is an action group containing at least one unfinished (uncompleted and undropped) subtask.
    HasIncompleteSubtasks,
}

impl BlockReason {
    /// Simplified Chinese label describing why the task is currently blocked.
    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::ProjectClosed => "所属项目已结束",
            Self::AncestorClosed => "父任务已结束",
            Self::ProjectOnHold => "所属项目已搁置",
            Self::TagOnHold => "关联标签已搁置",
            Self::Deferred => "未到推迟日期",
            Self::SequentialOrder => "等待前序任务完成",
            Self::HasIncompleteSubtasks => "等待子任务完成",
        }
    }
}

/// View-level task status filter switch (`F-56`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskViewFilter {
    /// Only executable tasks designated as a Next Action (`is_next_action == true`).
    NextOnly,
    /// Only currently executable tasks (`availability == TaskAvailability::Available`).
    AvailableOnly,
    /// All remaining (uncompleted, undropped, non-closed-ancestor, non-closed-project) tasks.
    #[default]
    Remaining,
    /// All non-deleted tasks including `Completed` and `Dropped`.
    All,
}

impl TaskViewFilter {
    /// Converts a legacy `include_closed: bool` flag into the equivalent [`TaskViewFilter`].
    pub const fn from_include_closed(include_closed: bool) -> Self {
        if include_closed {
            Self::All
        } else {
            Self::Remaining
        }
    }

    /// Returns whether a task with the given computed orthogonal state passes this filter.
    pub const fn matches(
        self,
        availability: TaskAvailability,
        is_next_action: bool,
        is_effectively_closed: bool,
    ) -> bool {
        match self {
            Self::NextOnly => matches!(availability, TaskAvailability::Available) && is_next_action,
            Self::AvailableOnly => matches!(availability, TaskAvailability::Available),
            Self::Remaining => !is_effectively_closed,
            Self::All => true,
        }
    }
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
    #[serde(default)]
    pub block_reason: Option<BlockReason>,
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

/// Project-level context supplied to [`evaluate_container_tasks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectEvalContext {
    pub project_type: ProjectType,
    pub status: ProjectStatus,
    pub defer_at: Option<FloatingLocalDateTime>,
    pub planned_at: Option<FloatingLocalDateTime>,
    pub due_at: Option<FloatingLocalDateTime>,
    pub flagged: bool,
}

/// Minimal per-task input supplied to [`evaluate_container_tasks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskEvalInput {
    pub id: Uuid,
    pub parent_task_id: Option<Uuid>,
    pub order_mode: OrderMode,
    pub sort_key: String,
    pub created_at: UtcTimestamp,
    pub defer_at: Option<FloatingLocalDateTime>,
    pub planned_at: Option<FloatingLocalDateTime>,
    pub due_at: Option<FloatingLocalDateTime>,
    pub flagged: bool,
    pub lifecycle_status: TaskLifecycleStatus,
    /// `true` when this task carries at least one tag whose status (or an ancestor tag's status)
    /// is [`TagStatus::OnHold`](crate::domain::models::TagStatus::OnHold).
    pub has_on_hold_tag: bool,
}

/// Fully evaluated orthogonal state and hierarchy metadata for a single task inside its container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvaluatedTaskNode {
    pub availability: TaskAvailability,
    pub block_reason: Option<BlockReason>,
    pub is_next_action: bool,
    pub has_closed_ancestor: bool,
    pub effective: EffectiveTaskAttributes,
    /// Number of non-deleted direct child subtasks.
    pub subtask_count: u32,
    /// Number of completed direct child subtasks.
    pub completed_subtask_count: u32,
    /// Zero-based nesting depth within the container (`0` for top-level tasks).
    pub depth: u32,
}

/// Output of [`evaluate_container_tasks`]: per-task evaluated state plus deterministic DFS pre-order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ContainerEvalOutput {
    pub by_id: HashMap<Uuid, EvaluatedTaskNode>,
    /// All task IDs in deterministic DFS pre-order (`sort_key ASC, created_at ASC, id ASC` per sibling group).
    pub dfs_order: Vec<Uuid>,
}

/// Evaluates orthogonal availability, [`BlockReason`], `is_next_action`, inherited attributes,
/// subtask progress counts, and tree depth for all non-deleted tasks inside a single container
/// (a project, or Inbox when `project` is `None`).
///
/// Uses an iterative DFS traversal so arbitrarily deep legacy task chains (> 256 levels) never
/// overflow the call stack, and handles hypothetical corrupted cycles defensively without dropping nodes.
pub fn evaluate_container_tasks(
    project: Option<&ProjectEvalContext>,
    tasks: &[TaskEvalInput],
    now_local: NaiveDateTime,
) -> ContainerEvalOutput {
    if tasks.is_empty() {
        return ContainerEvalOutput::default();
    }

    let task_by_id: HashMap<Uuid, &TaskEvalInput> = tasks.iter().map(|t| (t.id, t)).collect();
    let mut children_map: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    let mut roots: Vec<Uuid> = Vec::new();

    for task in tasks {
        match task.parent_task_id {
            Some(pid) if pid != task.id && task_by_id.contains_key(&pid) => {
                children_map.entry(pid).or_default().push(task.id);
            }
            _ => roots.push(task.id),
        }
    }

    let cmp_task_ids = |a: &Uuid, b: &Uuid| {
        let ta = task_by_id[a];
        let tb = task_by_id[b];
        ta.sort_key
            .cmp(&tb.sort_key)
            .then_with(|| ta.created_at.cmp(&tb.created_at))
            .then_with(|| ta.id.cmp(&tb.id))
    };

    roots.sort_by(cmp_task_ids);
    for child_list in children_map.values_mut() {
        child_list.sort_by(cmp_task_ids);
    }

    let project_closed = project.is_some_and(|p| p.status.is_closed());
    let project_on_hold = project.is_some_and(|p| p.status == ProjectStatus::OnHold);
    let project_is_sequential = matches!(
        project.map(|p| p.project_type),
        Some(ProjectType::Sequential)
    );
    let project_attrs = project.map(|p| InheritableAttributes {
        defer_at: p.defer_at.as_ref(),
        planned_at: p.planned_at.as_ref(),
        due_at: p.due_at.as_ref(),
        flagged: p.flagged,
    });

    struct Frame {
        id: Uuid,
        depth: u32,
        ancestor_closed: bool,
        ancestor_tag_on_hold: bool,
        seq_blocked: bool,
        /// Closest-to-farthest ancestor task IDs for exact `EffectiveTaskAttributes::resolve_with_sources`.
        ancestor_ids: Vec<Uuid>,
    }

    let mut by_id: HashMap<Uuid, EvaluatedTaskNode> = HashMap::with_capacity(tasks.len());
    let mut dfs_order: Vec<Uuid> = Vec::with_capacity(tasks.len());
    let mut visited: HashSet<Uuid> = HashSet::with_capacity(tasks.len());

    let push_sibling_frames = |stack: &mut Vec<Frame>,
                               sibling_ids: &[Uuid],
                               container_is_sequential: bool,
                               depth: u32,
                               ancestor_closed: bool,
                               ancestor_tag_on_hold: bool,
                               ancestor_seq_blocked: bool,
                               ancestor_ids: &[Uuid]| {
        // Compute sequential blocking forward across siblings, then push in reverse so LIFO
        // pops them in exact forward sibling order.
        let mut seen_unfinished_sibling = false;
        let mut frames = Vec::with_capacity(sibling_ids.len());
        for &sid in sibling_ids {
            let node = task_by_id[&sid];
            let seq_blocked_here = container_is_sequential && seen_unfinished_sibling;
            if !node.lifecycle_status.is_closed() {
                seen_unfinished_sibling = true;
            }
            frames.push(Frame {
                id: sid,
                depth,
                ancestor_closed,
                ancestor_tag_on_hold,
                seq_blocked: ancestor_seq_blocked || seq_blocked_here,
                ancestor_ids: ancestor_ids.to_vec(),
            });
        }
        for frame in frames.into_iter().rev() {
            stack.push(frame);
        }
    };

    let mut stack: Vec<Frame> = Vec::with_capacity(tasks.len());
    push_sibling_frames(
        &mut stack,
        &roots,
        project_is_sequential,
        0,
        false,
        false,
        false,
        &[],
    );

    loop {
        while let Some(frame) = stack.pop() {
            if !visited.insert(frame.id) {
                continue;
            }
            let node = task_by_id[&frame.id];

            let ancestor_attrs: Vec<InheritableAttributes<'_>> = frame
                .ancestor_ids
                .iter()
                .map(|aid| {
                    let anc = task_by_id[aid];
                    InheritableAttributes {
                        defer_at: anc.defer_at.as_ref(),
                        planned_at: anc.planned_at.as_ref(),
                        due_at: anc.due_at.as_ref(),
                        flagged: anc.flagged,
                    }
                })
                .collect();

            let effective = EffectiveTaskAttributes::resolve_with_sources(
                InheritableAttributes {
                    defer_at: node.defer_at.as_ref(),
                    planned_at: node.planned_at.as_ref(),
                    due_at: node.due_at.as_ref(),
                    flagged: node.flagged,
                },
                project_attrs.clone(),
                ancestor_attrs,
            );

            let children = children_map
                .get(&frame.id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let subtask_count = children.len() as u32;
            let mut completed_subtask_count = 0u32;
            let mut has_incomplete_subtasks = false;
            for cid in children {
                match task_by_id[cid].lifecycle_status {
                    TaskLifecycleStatus::Completed => completed_subtask_count += 1,
                    TaskLifecycleStatus::Active => has_incomplete_subtasks = true,
                    TaskLifecycleStatus::Dropped => {}
                }
            }

            let effective_tag_on_hold = frame.ancestor_tag_on_hold || node.has_on_hold_tag;
            let is_deferred = effective
                .effective_defer_at
                .as_ref()
                .is_some_and(|defer| defer.to_naive() > now_local);

            let (availability, block_reason) = match node.lifecycle_status {
                TaskLifecycleStatus::Completed => (TaskAvailability::Completed, None),
                TaskLifecycleStatus::Dropped => (TaskAvailability::Dropped, None),
                TaskLifecycleStatus::Active => {
                    if project_closed {
                        (TaskAvailability::Blocked, Some(BlockReason::ProjectClosed))
                    } else if frame.ancestor_closed {
                        (TaskAvailability::Blocked, Some(BlockReason::AncestorClosed))
                    } else if project_on_hold {
                        (TaskAvailability::Blocked, Some(BlockReason::ProjectOnHold))
                    } else if effective_tag_on_hold {
                        (TaskAvailability::Blocked, Some(BlockReason::TagOnHold))
                    } else if is_deferred {
                        (TaskAvailability::Blocked, Some(BlockReason::Deferred))
                    } else if frame.seq_blocked {
                        (
                            TaskAvailability::Blocked,
                            Some(BlockReason::SequentialOrder),
                        )
                    } else if has_incomplete_subtasks {
                        (
                            TaskAvailability::Blocked,
                            Some(BlockReason::HasIncompleteSubtasks),
                        )
                    } else {
                        (TaskAvailability::Available, None)
                    }
                }
            };

            dfs_order.push(frame.id);
            by_id.insert(
                frame.id,
                EvaluatedTaskNode {
                    availability,
                    block_reason,
                    is_next_action: false,
                    has_closed_ancestor: frame.ancestor_closed,
                    effective,
                    subtask_count,
                    completed_subtask_count,
                    depth: frame.depth,
                },
            );

            if !children.is_empty() {
                let mut child_ancestors = Vec::with_capacity(frame.ancestor_ids.len() + 1);
                // Prepend `frame.id` so `ancestor_ids` remains ordered closest-to-farthest.
                child_ancestors.push(frame.id);
                child_ancestors.extend_from_slice(&frame.ancestor_ids);

                push_sibling_frames(
                    &mut stack,
                    children,
                    node.order_mode == OrderMode::Sequential,
                    frame.depth.saturating_add(1),
                    frame.ancestor_closed || node.lifecycle_status.is_closed(),
                    effective_tag_on_hold,
                    frame.seq_blocked,
                    &child_ancestors,
                );
            }
        }

        // Defensive fallback for any disconnected cycle in corrupted legacy DBs.
        if visited.len() >= tasks.len() {
            break;
        }
        let mut remaining: Vec<Uuid> = tasks
            .iter()
            .filter(|t| !visited.contains(&t.id))
            .map(|t| t.id)
            .collect();
        remaining.sort_by(cmp_task_ids);
        push_sibling_frames(
            &mut stack,
            &remaining,
            project_is_sequential,
            0,
            false,
            false,
            false,
            &[],
        );
    }

    // Assign `is_next_action` per requirements spec lines 125 & 131:
    // - Inbox (`None`) and `SingleActions` projects: every `Available` task is a next action.
    // - `Sequential` and `Parallel` projects: the first `Available` task in DFS pre-order is the next action.
    let all_available_are_next = match project.map(|p| p.project_type) {
        None | Some(ProjectType::SingleActions) => true,
        Some(ProjectType::Sequential | ProjectType::Parallel) => false,
    };

    let mut assigned_first_next = false;
    for tid in &dfs_order {
        if let Some(eval) = by_id.get_mut(tid)
            && eval.availability == TaskAvailability::Available
        {
            if all_available_are_next {
                eval.is_next_action = true;
            } else if !assigned_first_next {
                eval.is_next_action = true;
                assigned_first_next = true;
            }
        }
    }

    ContainerEvalOutput { by_id, dfs_order }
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
                planned_at: None,
                due_at: Some(&task_due),
                flagged: false,
            },
            [InheritableAttributes {
                defer_at: Some(&proj_defer),
                planned_at: None,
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
                planned_at: None,
                due_at: Some(&subtask_due),
                flagged: false,
            },
            [
                // Project
                InheritableAttributes {
                    defer_at: Some(&project_defer),
                    planned_at: None,
                    due_at: Some(&project_due),
                    flagged: false,
                },
                // Grandparent Task (defer_at = None, earliest due_at, flagged = true)
                InheritableAttributes {
                    defer_at: None,
                    planned_at: None,
                    due_at: Some(&grandparent_due),
                    flagged: true,
                },
                // Parent Task (latest defer_at, due_at = None)
                InheritableAttributes {
                    defer_at: Some(&parent_defer),
                    planned_at: None,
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
                planned_at: None,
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
                planned_at: None,
                due_at: Some(&subtask_due),
                flagged: false,
            },
            [
                InheritableAttributes {
                    defer_at: Some(&project_defer),
                    planned_at: None,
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
                planned_at: None,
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
                planned_at: None,
                due_at: None,
                flagged: false,
            },
            [
                InheritableAttributes {
                    defer_at: None,
                    planned_at: None,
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
                planned_at: None,
                due_at: Some(&subtask_due),
                flagged: true,
            },
            [
                InheritableAttributes::default(),
                InheritableAttributes {
                    defer_at: None,
                    planned_at: None,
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
            planned_at: None,
            due_at: Some(normalize_due_at("2026-12-05T23:59").unwrap()),
            flagged: true,
            estimated_minutes: Some(15),
            repeat_rule: None,
            notification_offsets_json: None,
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
            block_reason: None,
            is_next: true,
            urgency: TaskUrgency::DueSoon,
            effective: EffectiveTaskAttributes {
                effective_defer_at: task.defer_at,
                effective_planned_at: task.planned_at,
                effective_due_at: task.due_at,
                due_inherited: false,
                defer_inheritance_source: None,
                planned_inheritance_source: None,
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

    #[test]
    fn evaluate_container_tasks_covers_sequential_dropped_action_groups_and_next_actions() {
        let now = chrono::NaiveDate::from_ymd_opt(2026, 12, 4)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        let ts = UtcTimestamp::parse("2026-12-04T00:00:00.000Z").unwrap();

        let t_dropped = Uuid::new_v4();
        let t_group = Uuid::new_v4();
        let t_child1 = Uuid::new_v4();
        let t_child2 = Uuid::new_v4();
        let t_after = Uuid::new_v4();
        let t_after_child = Uuid::new_v4();

        let proj = ProjectEvalContext {
            project_type: ProjectType::Sequential,
            status: ProjectStatus::Active,
            defer_at: None,
            planned_at: None,
            due_at: None,
            flagged: false,
        };

        let make = |id, parent, order_mode, sort_key: &str, status| TaskEvalInput {
            id,
            parent_task_id: parent,
            order_mode,
            sort_key: sort_key.to_string(),
            created_at: ts.clone(),
            defer_at: None,
            planned_at: None,
            due_at: None,
            flagged: false,
            lifecycle_status: status,
            has_on_hold_tag: false,
        };

        let tasks = vec![
            // Dropped first task must NOT block `t_group`!
            make(
                t_dropped,
                None,
                OrderMode::Parallel,
                "a0",
                TaskLifecycleStatus::Dropped,
            ),
            // Second task is a sequential action group with two subtasks
            make(
                t_group,
                None,
                OrderMode::Sequential,
                "a1",
                TaskLifecycleStatus::Active,
            ),
            make(
                t_child1,
                Some(t_group),
                OrderMode::Parallel,
                "a0",
                TaskLifecycleStatus::Active,
            ),
            make(
                t_child2,
                Some(t_group),
                OrderMode::Parallel,
                "a1",
                TaskLifecycleStatus::Active,
            ),
            // Third top-level task & its child are both blocked by `t_group`!
            make(
                t_after,
                None,
                OrderMode::Parallel,
                "a2",
                TaskLifecycleStatus::Active,
            ),
            make(
                t_after_child,
                Some(t_after),
                OrderMode::Parallel,
                "a0",
                TaskLifecycleStatus::Active,
            ),
        ];

        let out = evaluate_container_tasks(Some(&proj), &tasks, now);
        assert_eq!(
            out.dfs_order,
            vec![
                t_dropped,
                t_group,
                t_child1,
                t_child2,
                t_after,
                t_after_child
            ]
        );

        assert_eq!(
            out.by_id[&t_dropped].availability,
            TaskAvailability::Dropped
        );
        assert_eq!(out.by_id[&t_dropped].block_reason, None);
        assert!(!out.by_id[&t_dropped].is_next_action);

        assert_eq!(out.by_id[&t_group].availability, TaskAvailability::Blocked);
        assert_eq!(
            out.by_id[&t_group].block_reason,
            Some(BlockReason::HasIncompleteSubtasks)
        );
        assert_eq!(out.by_id[&t_group].subtask_count, 2);
        assert_eq!(out.by_id[&t_group].completed_subtask_count, 0);
        assert_eq!(out.by_id[&t_group].depth, 0);

        assert_eq!(
            out.by_id[&t_child1].availability,
            TaskAvailability::Available
        );
        assert!(out.by_id[&t_child1].is_next_action);
        assert_eq!(out.by_id[&t_child1].depth, 1);

        assert_eq!(out.by_id[&t_child2].availability, TaskAvailability::Blocked);
        assert_eq!(
            out.by_id[&t_child2].block_reason,
            Some(BlockReason::SequentialOrder)
        );
        assert!(!out.by_id[&t_child2].is_next_action);

        assert_eq!(out.by_id[&t_after].availability, TaskAvailability::Blocked);
        assert_eq!(
            out.by_id[&t_after].block_reason,
            Some(BlockReason::SequentialOrder)
        );
        assert_eq!(
            out.by_id[&t_after_child].availability,
            TaskAvailability::Blocked
        );
        assert_eq!(
            out.by_id[&t_after_child].block_reason,
            Some(BlockReason::SequentialOrder)
        );
    }

    #[test]
    fn evaluate_container_tasks_distinguishes_parallel_vs_single_actions_next_actions() {
        let now = chrono::NaiveDate::from_ymd_opt(2026, 12, 4)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        let ts = UtcTimestamp::parse("2026-12-04T00:00:00.000Z").unwrap();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let c = Uuid::new_v4();

        let tasks = vec![
            TaskEvalInput {
                id: a,
                parent_task_id: None,
                order_mode: OrderMode::Parallel,
                sort_key: "a0".into(),
                created_at: ts.clone(),
                defer_at: Some(normalize_defer_at("2026-12-05").unwrap()),
                planned_at: None,
                due_at: None,
                flagged: false,
                lifecycle_status: TaskLifecycleStatus::Active,
                has_on_hold_tag: false,
            },
            TaskEvalInput {
                id: b,
                parent_task_id: None,
                order_mode: OrderMode::Parallel,
                sort_key: "a1".into(),
                created_at: ts.clone(),
                defer_at: None,
                planned_at: None,
                due_at: None,
                flagged: false,
                lifecycle_status: TaskLifecycleStatus::Active,
                has_on_hold_tag: false,
            },
            TaskEvalInput {
                id: c,
                parent_task_id: None,
                order_mode: OrderMode::Parallel,
                sort_key: "a2".into(),
                created_at: ts,
                defer_at: None,
                planned_at: None,
                due_at: None,
                flagged: false,
                lifecycle_status: TaskLifecycleStatus::Active,
                has_on_hold_tag: false,
            },
        ];

        // Parallel: `a` is deferred, both `b` and `c` are Available, only `b` (first) is Next Action.
        let parallel = ProjectEvalContext {
            project_type: ProjectType::Parallel,
            status: ProjectStatus::Active,
            defer_at: None,
            planned_at: None,
            due_at: None,
            flagged: false,
        };
        let p_out = evaluate_container_tasks(Some(&parallel), &tasks, now);
        assert_eq!(p_out.by_id[&a].block_reason, Some(BlockReason::Deferred));
        assert_eq!(p_out.by_id[&b].availability, TaskAvailability::Available);
        assert!(p_out.by_id[&b].is_next_action);
        assert_eq!(p_out.by_id[&c].availability, TaskAvailability::Available);
        assert!(!p_out.by_id[&c].is_next_action);

        // SingleActions: `a` is deferred, BOTH `b` and `c` are Available AND Next Actions!
        let single = ProjectEvalContext {
            project_type: ProjectType::SingleActions,
            ..parallel
        };
        let s_out = evaluate_container_tasks(Some(&single), &tasks, now);
        assert_eq!(s_out.by_id[&a].block_reason, Some(BlockReason::Deferred));
        assert!(s_out.by_id[&b].is_next_action);
        assert!(s_out.by_id[&c].is_next_action);
    }
}
