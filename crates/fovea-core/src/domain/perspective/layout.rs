//! Grouping and sorting of matched tasks (`perspectives.group_by`, `sort_by`, `sort_order`).

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::eval::floating_date;
use super::rule::snake_case_enum;
use crate::domain::models::{SortOrder, Tag, TaskItemView};
use crate::domain::state::TaskAvailability;
use crate::error::{CoreError, CoreResult};

snake_case_enum! {
    /// Grouping dimension stored in `perspectives.group_by` (`NULL` means [`Self::None`]).
    #[derive(Default, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    PerspectiveGroupBy, "perspective group_by" {
        /// A single `全部` group.
        #[default]
        None => "none", "不分组";
        /// Inbox first, then one group per project.
        Project => "project", "按项目";
        /// One group per directly attached tag (a task may appear in several), then `无标签`.
        Tag => "tag", "按标签";
        /// Calendar buckets of the effective due date.
        Due => "due", "按截止日期";
        /// Calendar buckets of the effective planned date (`OPT-17`).
        Planned => "planned", "按计划日期";
        /// Calendar buckets of the effective defer date.
        Defer => "defer", "按推迟日期";
        /// Effectively flagged first, then unflagged.
        Flagged => "flagged", "按旗标";
        /// Availability: available, blocked, completed, dropped.
        Status => "status", "按状态";
    }
}

snake_case_enum! {
    /// Sort key stored in `perspectives.sort_by` (`NULL` means [`Self::Manual`]).
    #[derive(Default, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    PerspectiveSortBy, "perspective sort_by" {
        /// Keep the caller's input (outline) order; `sort_order` is ignored.
        #[default]
        Manual => "manual", "手动顺序";
        /// Effective due date-time.
        Due => "due", "截止日期";
        /// Effective planned date-time (`OPT-17`).
        Planned => "planned", "计划日期";
        /// Effective defer date-time.
        Defer => "defer", "推迟日期";
        /// Title, case-insensitive, Unicode code-point order.
        Title => "title", "标题";
        /// Creation time.
        Created => "created", "创建时间";
        /// Last modification time.
        Modified => "modified", "修改时间";
        /// Completion time.
        Completed => "completed", "完成时间";
        /// Estimated minutes.
        Estimate => "estimate", "预计时长";
        /// Effective flag (ascending puts flagged tasks first).
        Flagged => "flagged", "旗标";
    }
}

macro_rules! nullable_column {
    ($name:ident, $default:ident) => {
        impl $name {
            /// Decodes the nullable SQLite column (`NULL` -> the default variant).
            pub fn from_column(value: Option<&str>) -> CoreResult<Self> {
                value.map_or(Ok(Self::$default), Self::from_str)
            }

            /// Encodes for the nullable SQLite column (the default variant -> `NULL`).
            pub const fn to_column(self) -> Option<&'static str> {
                match self {
                    Self::$default => None,
                    other => Some(other.as_str()),
                }
            }
        }
    };
}

nullable_column!(PerspectiveGroupBy, None);
nullable_column!(PerspectiveSortBy, Manual);

/// Calendar bucket of a date relative to today, used by `due` / `defer` grouping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DateBucket {
    /// Before today.
    Past,
    /// Today (regardless of time of day, so a due time that already passed today stays here).
    Today,
    /// Today + 1.
    Tomorrow,
    /// Today + 2 ..= today + 7.
    NextSevenDays,
    /// After today + 7.
    Later,
    /// No date.
    NoDate,
}

impl DateBucket {
    /// Every bucket in display order.
    pub const ALL: [Self; 6] = [
        Self::Past,
        Self::Today,
        Self::Tomorrow,
        Self::NextSevenDays,
        Self::Later,
        Self::NoDate,
    ];

    /// Classifies an optional local calendar date relative to `today`.
    pub fn classify(date: Option<NaiveDate>, today: NaiveDate) -> Self {
        let Some(date) = date else {
            return Self::NoDate;
        };
        // A signed day difference cannot overflow even at the ends of the calendar.
        match date.signed_duration_since(today).num_days() {
            ..0 => Self::Past,
            0 => Self::Today,
            1 => Self::Tomorrow,
            2..=7 => Self::NextSevenDays,
            _ => Self::Later,
        }
    }

    /// Stable snake_case name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Past => "past",
            Self::Today => "today",
            Self::Tomorrow => "tomorrow",
            Self::NextSevenDays => "next_seven_days",
            Self::Later => "later",
            Self::NoDate => "no_date",
        }
    }

    /// Simplified Chinese bucket label (matches the Forecast view's `过去` wording).
    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::Past => "过去",
            Self::Today => "今天",
            Self::Tomorrow => "明天",
            Self::NextSevenDays => "未来 7 天",
            Self::Later => "更晚",
            Self::NoDate => "无日期",
        }
    }
}

/// Identity of one result group.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PerspectiveGroupKey {
    /// The single group produced by [`PerspectiveGroupBy::None`].
    All,
    /// Tasks without a project.
    Inbox,
    Project(Uuid),
    Tag(Uuid),
    /// Tasks with no tags (tag grouping).
    Untagged,
    Due(DateBucket),
    Planned(DateBucket),
    Defer(DateBucket),
    Flagged(bool),
    Status(TaskAvailability),
}

/// One non-empty group of matched tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerspectiveGroup {
    pub key: PerspectiveGroupKey,
    /// Simplified Chinese display title (project / tag title, or a fixed label).
    pub title: String,
    /// Indices into the evaluated task slice, in the perspective's sort order.
    pub task_indices: Vec<usize>,
}

/// Sorts `indices` (initially ascending input positions) by the perspective sort key.
///
/// Missing values go last in both directions, `Desc` reverses only the primary key, and the
/// input position is the final tie-break, which makes the order total and deterministic.
pub(super) fn sort_matches(
    indices: &mut [usize],
    tasks: &[TaskItemView],
    sort_by: PerspectiveSortBy,
    order: SortOrder,
) {
    match sort_by {
        PerspectiveSortBy::Manual => {}
        PerspectiveSortBy::Due => sort_by_key(indices, order, |i| {
            tasks[i].effective.effective_due_at.as_ref()
        }),
        PerspectiveSortBy::Planned => sort_by_key(indices, order, |i| {
            tasks[i].effective.effective_planned_at.as_ref()
        }),
        PerspectiveSortBy::Defer => sort_by_key(indices, order, |i| {
            tasks[i].effective.effective_defer_at.as_ref()
        }),
        PerspectiveSortBy::Completed => {
            sort_by_key(indices, order, |i| tasks[i].task.completed_at.as_ref())
        }
        PerspectiveSortBy::Created => {
            sort_by_key(indices, order, |i| Some(&tasks[i].task.created_at))
        }
        PerspectiveSortBy::Modified => {
            sort_by_key(indices, order, |i| Some(&tasks[i].task.modified_at))
        }
        PerspectiveSortBy::Estimate => {
            sort_by_key(indices, order, |i| tasks[i].task.estimated_minutes)
        }
        // `false < true`, so keying on "not flagged" puts flagged tasks first when ascending.
        PerspectiveSortBy::Flagged => sort_by_key(indices, order, |i| {
            Some(!tasks[i].effective.effective_flagged)
        }),
        PerspectiveSortBy::Title => {
            sort_by_key(indices, order, |i| Some(tasks[i].task.title.to_lowercase()))
        }
    }
}

/// Decorate-sort-undecorate so each key (possibly an allocated lowercase title) is computed
/// once per task instead of once per comparison.
fn sort_by_key<K: Ord>(indices: &mut [usize], order: SortOrder, key: impl Fn(usize) -> Option<K>) {
    let mut keyed: Vec<(Option<K>, usize)> = indices.iter().map(|&i| (key(i), i)).collect();
    keyed.sort_unstable_by(|(key_a, index_a), (key_b, index_b)| {
        compare_keys(key_a.as_ref(), key_b.as_ref(), order).then(index_a.cmp(index_b))
    });
    for (slot, (_, index)) in indices.iter_mut().zip(keyed) {
        *slot = index;
    }
}

fn compare_keys<K: Ord>(a: Option<&K>, b: Option<&K>, order: SortOrder) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => match order {
            SortOrder::Asc => a.cmp(b),
            SortOrder::Desc => b.cmp(a),
        },
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// Position of a group in the result; compared field by field.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct GroupRank {
    tier: u8,
    /// Smallest input position among the group's tasks (orders project groups).
    first_position: usize,
    sort_key: String,
    title: String,
    id: Option<Uuid>,
}

struct GroupCollector {
    slots: HashMap<PerspectiveGroupKey, usize>,
    groups: Vec<(GroupRank, PerspectiveGroup)>,
}

impl GroupCollector {
    fn add(
        &mut self,
        key: PerspectiveGroupKey,
        view: &TaskItemView,
        tag: Option<&Tag>,
        index: usize,
    ) {
        let slot = match self.slots.get(&key) {
            Some(&slot) => slot,
            None => {
                let rank = group_rank(&key, tag, index);
                let title = group_title(&key, view, tag);
                self.groups.push((
                    rank,
                    PerspectiveGroup {
                        key: key.clone(),
                        title,
                        task_indices: Vec::new(),
                    },
                ));
                self.slots.insert(key, self.groups.len() - 1);
                self.groups.len() - 1
            }
        };
        let (rank, group) = &mut self.groups[slot];
        rank.first_position = rank.first_position.min(index);
        // A tag listed twice on one task must not duplicate the task inside its group.
        if group.task_indices.last() != Some(&index) {
            group.task_indices.push(index);
        }
    }
}

/// Distributes already-sorted matches into ordered, non-empty groups.
pub(super) fn group_matches(
    sorted: &[usize],
    tasks: &[TaskItemView],
    group_by: PerspectiveGroupBy,
    today: NaiveDate,
) -> Vec<PerspectiveGroup> {
    if sorted.is_empty() {
        return Vec::new();
    }
    if group_by == PerspectiveGroupBy::None {
        return vec![PerspectiveGroup {
            key: PerspectiveGroupKey::All,
            title: "全部".to_string(),
            task_indices: sorted.to_vec(),
        }];
    }

    let mut collector = GroupCollector {
        slots: HashMap::new(),
        groups: Vec::new(),
    };
    for &index in sorted {
        let view = &tasks[index];
        match group_by {
            PerspectiveGroupBy::Tag if !view.tags.is_empty() => {
                for tag in &view.tags {
                    collector.add(PerspectiveGroupKey::Tag(tag.id), view, Some(tag), index);
                }
            }
            PerspectiveGroupBy::Tag => {
                collector.add(PerspectiveGroupKey::Untagged, view, None, index);
            }
            PerspectiveGroupBy::Project => {
                let key = match view.task.project_id {
                    Some(project_id) => PerspectiveGroupKey::Project(project_id),
                    None => PerspectiveGroupKey::Inbox,
                };
                collector.add(key, view, None, index);
            }
            PerspectiveGroupBy::Due => {
                let date = view.effective.effective_due_at.as_ref().map(floating_date);
                let key = PerspectiveGroupKey::Due(DateBucket::classify(date, today));
                collector.add(key, view, None, index);
            }
            PerspectiveGroupBy::Planned => {
                let date = view
                    .effective
                    .effective_planned_at
                    .as_ref()
                    .map(floating_date);
                let key = PerspectiveGroupKey::Planned(DateBucket::classify(date, today));
                collector.add(key, view, None, index);
            }
            PerspectiveGroupBy::Defer => {
                let date = view
                    .effective
                    .effective_defer_at
                    .as_ref()
                    .map(floating_date);
                let key = PerspectiveGroupKey::Defer(DateBucket::classify(date, today));
                collector.add(key, view, None, index);
            }
            PerspectiveGroupBy::Flagged => {
                let key = PerspectiveGroupKey::Flagged(view.effective.effective_flagged);
                collector.add(key, view, None, index);
            }
            PerspectiveGroupBy::Status => {
                collector.add(
                    PerspectiveGroupKey::Status(view.availability),
                    view,
                    None,
                    index,
                );
            }
            PerspectiveGroupBy::None => {}
        }
    }

    let mut groups = collector.groups;
    groups.sort_by(|(a, _), (b, _)| a.cmp(b));
    groups.into_iter().map(|(_, group)| group).collect()
}

fn group_rank(key: &PerspectiveGroupKey, tag: Option<&Tag>, index: usize) -> GroupRank {
    let mut rank = GroupRank {
        tier: 0,
        first_position: 0,
        sort_key: String::new(),
        title: String::new(),
        id: None,
    };
    match key {
        PerspectiveGroupKey::All | PerspectiveGroupKey::Inbox => {}
        PerspectiveGroupKey::Project(id) => {
            rank.tier = 1;
            rank.first_position = index;
            rank.id = Some(*id);
        }
        PerspectiveGroupKey::Tag(id) => {
            if let Some(tag) = tag {
                rank.sort_key.clone_from(&tag.sort_key);
                rank.title.clone_from(&tag.title);
            }
            rank.id = Some(*id);
        }
        PerspectiveGroupKey::Untagged => rank.tier = 1,
        PerspectiveGroupKey::Due(bucket)
        | PerspectiveGroupKey::Planned(bucket)
        | PerspectiveGroupKey::Defer(bucket) => {
            rank.tier = *bucket as u8;
        }
        PerspectiveGroupKey::Flagged(flagged) => rank.tier = u8::from(!flagged),
        PerspectiveGroupKey::Status(availability) => {
            rank.tier = match availability {
                TaskAvailability::Available => 0,
                TaskAvailability::Blocked => 1,
                TaskAvailability::Completed => 2,
                TaskAvailability::Dropped => 3,
            };
        }
    }
    rank
}

fn group_title(key: &PerspectiveGroupKey, view: &TaskItemView, tag: Option<&Tag>) -> String {
    let title = match key {
        PerspectiveGroupKey::All => "全部",
        PerspectiveGroupKey::Inbox => "收件箱",
        PerspectiveGroupKey::Project(_) => {
            return view
                .project_title
                .clone()
                .unwrap_or_else(|| "未命名项目".to_string());
        }
        PerspectiveGroupKey::Tag(_) => {
            return tag.map(|tag| tag.title.clone()).unwrap_or_default();
        }
        PerspectiveGroupKey::Untagged => "无标签",
        PerspectiveGroupKey::Due(DateBucket::NoDate) => "无截止日期",
        PerspectiveGroupKey::Planned(DateBucket::NoDate) => "无计划日期",
        PerspectiveGroupKey::Defer(DateBucket::NoDate) => "无推迟日期",
        PerspectiveGroupKey::Due(bucket)
        | PerspectiveGroupKey::Planned(bucket)
        | PerspectiveGroupKey::Defer(bucket) => bucket.label_zh(),
        PerspectiveGroupKey::Flagged(true) => "已标注",
        PerspectiveGroupKey::Flagged(false) => "未标注",
        PerspectiveGroupKey::Status(availability) => availability_label_zh(*availability),
    };
    title.to_string()
}

fn availability_label_zh(availability: TaskAvailability) -> &'static str {
    match availability {
        TaskAvailability::Available => "可执行",
        TaskAvailability::Blocked => "被阻塞",
        TaskAvailability::Completed => "已完成",
        TaskAvailability::Dropped => "已放弃",
    }
}
