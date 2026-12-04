//! Pure, in-memory planning of an import-merge (`F-71`).
//!
//! [`plan_merge`] takes the complete local snapshot plus the incoming document and returns the
//! exact set of rows to upsert. It never touches SQLite, which keeps the merge and repair rules
//! deterministic: every timestamp it writes derives from the caller-supplied `now`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;

use uuid::Uuid;

use super::{
    ExportDocument, FolderRecord, ImportRepairStats, ImportReport, ImportTableStats,
    PerspectiveRecord, ProjectRecord, SettingRecord, TagRecord, TaskRecord, TaskTagRecord,
};
use crate::domain::UtcTimestamp;
use crate::error::{CoreError, CoreResult};

/// Rows that differ from the local database after merging and repairing, plus the report.
pub(super) struct MergePlan {
    pub folders: Vec<FolderRecord>,
    pub projects: Vec<ProjectRecord>,
    pub tasks: Vec<TaskRecord>,
    pub tags: Vec<TagRecord>,
    pub task_tags: Vec<TaskTagRecord>,
    pub perspectives: Vec<PerspectiveRecord>,
    pub settings: Vec<SettingRecord>,
    pub report: ImportReport,
}

/// A record that merges by primary key with last-writer-wins on `modified_at`.
trait Keyed: Clone + PartialEq {
    type Key: Ord + Clone + Display;
    const TABLE: &'static str;

    fn key(&self) -> Self::Key;
    fn modified_at(&self) -> &UtcTimestamp;
}

/// A UUID-keyed record carrying a soft-delete tombstone.
trait Entity: Keyed<Key = Uuid> {
    fn set_modified_at(&mut self, ts: UtcTimestamp);
    fn deleted_at(&self) -> Option<&UtcTimestamp>;
    fn set_deleted_at(&mut self, ts: Option<UtcTimestamp>);

    fn is_active(&self) -> bool {
        self.deleted_at().is_none()
    }
}

/// An entity nested under an optional parent of the same table.
trait Nested: Entity {
    fn parent(&self) -> Option<Uuid>;
    fn set_parent(&mut self, parent: Option<Uuid>);
}

macro_rules! impl_entity {
    ($record:ty, $table:literal) => {
        impl Keyed for $record {
            type Key = Uuid;
            const TABLE: &'static str = $table;

            fn key(&self) -> Uuid {
                self.id
            }

            fn modified_at(&self) -> &UtcTimestamp {
                &self.modified_at
            }
        }

        impl Entity for $record {
            fn set_modified_at(&mut self, ts: UtcTimestamp) {
                self.modified_at = ts;
            }

            fn deleted_at(&self) -> Option<&UtcTimestamp> {
                self.deleted_at.as_ref()
            }

            fn set_deleted_at(&mut self, ts: Option<UtcTimestamp>) {
                self.deleted_at = ts;
            }
        }
    };
}

macro_rules! impl_nested {
    ($record:ty, $parent:ident) => {
        impl Nested for $record {
            fn parent(&self) -> Option<Uuid> {
                self.$parent
            }

            fn set_parent(&mut self, parent: Option<Uuid>) {
                self.$parent = parent;
            }
        }
    };
}

impl_entity!(FolderRecord, "folders");
impl_entity!(ProjectRecord, "projects");
impl_entity!(TaskRecord, "tasks");
impl_entity!(TagRecord, "tags");
impl_entity!(TaskTagRecord, "task_tags");
impl_entity!(PerspectiveRecord, "perspectives");

impl_nested!(FolderRecord, parent_folder_id);
impl_nested!(TaskRecord, parent_task_id);
impl_nested!(TagRecord, parent_tag_id);

impl Keyed for SettingRecord {
    type Key = String;
    const TABLE: &'static str = "settings";

    fn key(&self) -> String {
        self.key.clone()
    }

    fn modified_at(&self) -> &UtcTimestamp {
        &self.modified_at
    }
}

/// One table's merged rows alongside the untouched local rows they are diffed against.
struct Table<R: Keyed> {
    original: BTreeMap<R::Key, R>,
    rows: BTreeMap<R::Key, R>,
    stats: ImportTableStats,
}

impl<R: Keyed> Table<R> {
    fn from_local(local: Vec<R>) -> Self {
        let original: BTreeMap<R::Key, R> = local.into_iter().map(|r| (r.key(), r)).collect();
        Self {
            rows: original.clone(),
            original,
            stats: ImportTableStats::default(),
        }
    }

    /// Merges one incoming record: insert when absent, replace when strictly newer, else keep.
    fn absorb(&mut self, incoming: &R) {
        let key = incoming.key();
        let local_modified_at = self.rows.get(&key).map(|row| row.modified_at().clone());
        match local_modified_at {
            None => {
                self.rows.insert(key, incoming.clone());
                self.stats.inserted += 1;
            }
            Some(local) if incoming.modified_at() > &local => {
                self.rows.insert(key, incoming.clone());
                self.stats.updated += 1;
            }
            Some(_) => self.stats.unchanged += 1,
        }
    }

    fn absorb_all(&mut self, incoming: &[R]) {
        for record in incoming {
            self.absorb(record);
        }
    }

    /// Returns the rows that are new or differ from the local database, plus the merge stats.
    fn into_changes(self) -> (Vec<R>, ImportTableStats) {
        let Self {
            original,
            rows,
            stats,
        } = self;
        let changed = rows
            .into_values()
            .filter(|row| original.get(&row.key()) != Some(row))
            .collect();
        (changed, stats)
    }
}

/// Plans the full merge of `incoming` into `local`, stamping repaired rows with `now`.
pub(super) fn plan_merge(
    local: ExportDocument,
    incoming: &ExportDocument,
    now: &UtcTimestamp,
) -> CoreResult<MergePlan> {
    validate_incoming(incoming)?;

    let mut folders = Table::from_local(local.folders);
    folders.absorb_all(&incoming.folders);
    let mut projects = Table::from_local(local.projects);
    projects.absorb_all(&incoming.projects);
    let mut tasks = Table::from_local(local.tasks);
    tasks.absorb_all(&incoming.tasks);
    let mut tags = Table::from_local(local.tags);
    tags.absorb_all(&incoming.tags);
    let mut perspectives = Table::from_local(local.perspectives);
    perspectives.absorb_all(&incoming.perspectives);
    let mut settings = Table::from_local(local.settings);
    settings.absorb_all(&incoming.settings);

    let mut repairs = ImportRepairStats::default();

    // `task_tags.task_id` / `tag_id` are NOT NULL foreign keys, so a link whose task or tag row
    // exists nowhere cannot be stored even as a tombstone.
    let mut task_tags = Table::from_local(local.task_tags);
    for link in &incoming.task_tags {
        if tasks.rows.contains_key(&link.task_id) && tags.rows.contains_key(&link.tag_id) {
            task_tags.absorb(link);
        } else {
            repairs.task_tags_discarded += 1;
        }
    }

    repairs.folders_promoted_to_root += promote_dangling_parents(&mut folders.rows, now);
    repairs.hierarchy_cycles_broken += break_parent_cycles(&mut folders.rows, now);

    repair_project_folders(&mut projects.rows, &folders.rows, now, &mut repairs);

    // Collapse duplicate titles before the dangling pass so children of a folded tag follow it
    // to the surviving tag instead of being promoted to the root.
    let tag_remap = merge_duplicate_tags(&mut tags.rows, now, &mut repairs);
    repairs.tags_promoted_to_root += promote_dangling_parents(&mut tags.rows, now);
    repairs.hierarchy_cycles_broken += break_parent_cycles(&mut tags.rows, now);

    repair_tasks(&mut tasks.rows, &projects.rows, now, &mut repairs);
    repairs.hierarchy_cycles_broken += break_parent_cycles(&mut tasks.rows, now);

    repair_task_tags(
        &mut task_tags.rows,
        &tasks.rows,
        &tags.rows,
        &tag_remap,
        now,
        &mut repairs,
    );

    let (folders, folder_stats) = folders.into_changes();
    let (projects, project_stats) = projects.into_changes();
    let (tasks, task_stats) = tasks.into_changes();
    let (tags, tag_stats) = tags.into_changes();
    let (task_tags, task_tag_stats) = task_tags.into_changes();
    let (perspectives, perspective_stats) = perspectives.into_changes();
    let (settings, setting_stats) = settings.into_changes();

    Ok(MergePlan {
        folders,
        projects,
        tasks,
        tags,
        task_tags,
        perspectives,
        settings,
        report: ImportReport {
            source_schema_version: incoming.schema_version,
            source_exported_at: incoming.exported_at.clone(),
            folders: folder_stats,
            projects: project_stats,
            tasks: task_stats,
            tags: tag_stats,
            task_tags: task_tag_stats,
            perspectives: perspective_stats,
            settings: setting_stats,
            repairs,
        },
    })
}

// ---------------------------------------------------------------------------
// Incoming file validation
// ---------------------------------------------------------------------------

fn invalid_record<R: Keyed>(record: &R, problem: &str) -> CoreError {
    CoreError::Validation(format!(
        "import file {} record '{}' {problem}",
        R::TABLE,
        record.key()
    ))
}

fn ensure_unique_keys<R: Keyed>(records: &[R]) -> CoreResult<()> {
    let mut seen = BTreeSet::new();
    for record in records {
        if !seen.insert(record.key()) {
            return Err(invalid_record(record, "appears more than once"));
        }
    }
    Ok(())
}

fn ensure_title<R: Keyed>(record: &R, title: &str) -> CoreResult<()> {
    if title.trim().is_empty() {
        return Err(invalid_record(record, "has an empty title"));
    }
    Ok(())
}

fn ensure_not_own_parent<R: Nested>(record: &R) -> CoreResult<()> {
    if record.parent() == Some(record.key()) {
        return Err(invalid_record(record, "is its own parent"));
    }
    Ok(())
}

fn ensure_not_completed_and_dropped<R: Keyed>(
    record: &R,
    completed_at: &Option<UtcTimestamp>,
    dropped_at: &Option<UtcTimestamp>,
) -> CoreResult<()> {
    if completed_at.is_some() && dropped_at.is_some() {
        return Err(invalid_record(record, "is both completed and dropped"));
    }
    Ok(())
}

/// Rejects files that would violate a table `CHECK` constraint or are internally ambiguous,
/// naming the offending record instead of surfacing a raw SQLite constraint error.
fn validate_incoming(doc: &ExportDocument) -> CoreResult<()> {
    ensure_unique_keys(&doc.folders)?;
    ensure_unique_keys(&doc.projects)?;
    ensure_unique_keys(&doc.tasks)?;
    ensure_unique_keys(&doc.tags)?;
    ensure_unique_keys(&doc.task_tags)?;
    ensure_unique_keys(&doc.perspectives)?;
    ensure_unique_keys(&doc.settings)?;

    for folder in &doc.folders {
        ensure_title(folder, &folder.title)?;
        ensure_not_own_parent(folder)?;
    }
    for project in &doc.projects {
        ensure_title(project, &project.title)?;
        ensure_not_completed_and_dropped(project, &project.completed_at, &project.dropped_at)?;
        if project.review_interval_days == Some(0) {
            return Err(invalid_record(project, "has a zero review_interval_days"));
        }
    }
    for task in &doc.tasks {
        ensure_title(task, &task.title)?;
        ensure_not_own_parent(task)?;
        ensure_not_completed_and_dropped(task, &task.completed_at, &task.dropped_at)?;
    }
    for tag in &doc.tags {
        ensure_title(tag, &tag.title)?;
        ensure_not_own_parent(tag)?;
    }
    for perspective in &doc.perspectives {
        ensure_title(perspective, &perspective.title)?;
    }
    for setting in &doc.settings {
        if setting.key.trim().is_empty() {
            return Err(CoreError::Validation(
                "import file settings record has an empty key".to_string(),
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Repairs
// ---------------------------------------------------------------------------

/// Returns a timestamp strictly later than `current`: `now` when the clock is ahead, otherwise
/// `current + 1 ms`, so a repaired row always outranks every copy of itself that existed before.
fn bump(current: &UtcTimestamp, now: &UtcTimestamp) -> UtcTimestamp {
    if now > current {
        return now.clone();
    }
    current
        .to_millis()
        .checked_add(1)
        .and_then(|ms| UtcTimestamp::from_millis(ms).ok())
        .unwrap_or_else(|| current.clone())
}

fn touch<R: Entity>(row: &mut R, now: &UtcTimestamp) {
    let next = bump(row.modified_at(), now);
    row.set_modified_at(next);
}

fn soft_delete<R: Entity>(row: &mut R, now: &UtcTimestamp) {
    let next = bump(row.modified_at(), now);
    row.set_deleted_at(Some(next.clone()));
    row.set_modified_at(next);
}

/// Classifies every row id as existing (`false`) or existing and active (`true`).
fn activity_index<R: Entity>(rows: &BTreeMap<Uuid, R>) -> BTreeMap<Uuid, bool> {
    rows.iter()
        .map(|(id, row)| (*id, row.is_active()))
        .collect()
}

/// Decides whether a reference held by a row is dangling.
///
/// An active row needs an active target. A tombstone only needs its target row to exist, which
/// keeps the foreign key valid while preserving the tombstone's history.
fn is_dangling(holder_is_active: bool, target: Option<&bool>) -> bool {
    match target {
        None => true,
        Some(target_is_active) => holder_is_active && !target_is_active,
    }
}

/// Moves rows whose parent is missing or deleted to the root level. Returns how many active rows
/// were promoted.
fn promote_dangling_parents<R: Nested>(rows: &mut BTreeMap<Uuid, R>, now: &UtcTimestamp) -> usize {
    let index = activity_index(rows);
    let mut promoted = 0;
    for row in rows.values_mut() {
        let Some(parent) = row.parent() else {
            continue;
        };
        if is_dangling(row.is_active(), index.get(&parent)) {
            row.set_parent(None);
            touch(row, now);
            if row.is_active() {
                promoted += 1;
            }
        }
    }
    promoted
}

/// Breaks every parent cycle among active rows by promoting its most recently modified member
/// to the root level. Returns the number of cycles broken.
///
/// Two devices can each make a legal move (`A` under `B` on one, `B` under `A` on the other)
/// that only forms a cycle once merged. Left alone, such a cycle makes the whole subtree
/// unreachable from the root and trips the storage layer's corruption checks.
fn break_parent_cycles<R: Nested>(rows: &mut BTreeMap<Uuid, R>, now: &UtcTimestamp) -> usize {
    let active_parent = |rows: &BTreeMap<Uuid, R>, id: &Uuid| -> Option<Uuid> {
        let parent = rows.get(id).filter(|row| row.is_active())?.parent()?;
        rows.get(&parent)
            .is_some_and(|row| row.is_active())
            .then_some(parent)
    };

    let mut settled: BTreeSet<Uuid> = BTreeSet::new();
    let mut breakers: Vec<Uuid> = Vec::new();
    let starts: Vec<Uuid> = rows
        .values()
        .filter(|row| row.is_active())
        .map(|row| row.key())
        .collect();

    for start in starts {
        let mut path: Vec<Uuid> = Vec::new();
        let mut current = Some(start);
        while let Some(id) = current {
            if settled.contains(&id) {
                break;
            }
            if let Some(cycle_start) = path.iter().position(|seen| *seen == id) {
                let breaker = path[cycle_start..]
                    .iter()
                    .max_by(|a, b| (rows[*a].modified_at(), *a).cmp(&(rows[*b].modified_at(), *b)));
                if let Some(breaker) = breaker {
                    breakers.push(*breaker);
                }
                break;
            }
            path.push(id);
            current = active_parent(rows, &id);
        }
        settled.extend(path);
    }

    for id in &breakers {
        if let Some(row) = rows.get_mut(id) {
            row.set_parent(None);
            touch(row, now);
        }
    }
    breakers.len()
}

/// Moves projects whose folder is missing or deleted to the root level.
fn repair_project_folders(
    projects: &mut BTreeMap<Uuid, ProjectRecord>,
    folders: &BTreeMap<Uuid, FolderRecord>,
    now: &UtcTimestamp,
    repairs: &mut ImportRepairStats,
) {
    let folder_index = activity_index(folders);
    for project in projects.values_mut() {
        let Some(folder_id) = project.folder_id else {
            continue;
        };
        if is_dangling(project.is_active(), folder_index.get(&folder_id)) {
            project.folder_id = None;
            touch(project, now);
            if project.is_active() {
                repairs.projects_promoted_to_root += 1;
            }
        }
    }
}

/// Folds active tags sharing an identical title into the oldest one, returning the
/// `folded tag id -> surviving tag id` mapping so task links can follow.
///
/// Active tag titles are unique in SQLite, yet two devices can independently create a tag with
/// the same title. Keeping the earliest-created tag (ties broken by `id`) is deterministic, so
/// both devices converge on the same survivor regardless of import direction.
fn merge_duplicate_tags(
    tags: &mut BTreeMap<Uuid, TagRecord>,
    now: &UtcTimestamp,
    repairs: &mut ImportRepairStats,
) -> BTreeMap<Uuid, Uuid> {
    let mut by_title: BTreeMap<String, Vec<(UtcTimestamp, Uuid)>> = BTreeMap::new();
    for tag in tags.values().filter(|tag| tag.is_active()) {
        by_title
            .entry(tag.title.clone())
            .or_default()
            .push((tag.created_at.clone(), tag.id));
    }

    let mut remap: BTreeMap<Uuid, Uuid> = BTreeMap::new();
    for mut group in by_title.into_values() {
        if group.len() < 2 {
            continue;
        }
        group.sort();
        let survivor = group[0].1;
        for (_, folded) in group.into_iter().skip(1) {
            remap.insert(folded, survivor);
        }
    }

    for folded in remap.keys() {
        if let Some(tag) = tags.get_mut(folded) {
            soft_delete(tag, now);
            repairs.tags_merged_by_title += 1;
        }
    }

    for tag in tags.values_mut().filter(|tag| tag.is_active()) {
        if let Some(parent) = tag.parent_tag_id
            && let Some(survivor) = remap.get(&parent)
        {
            tag.parent_tag_id = (*survivor != tag.id).then_some(*survivor);
            touch(tag, now);
        }
    }

    remap
}

/// Returns tasks to the Inbox when their project is gone, then promotes tasks whose parent is
/// gone or sits in a different project to the top level of their own project.
fn repair_tasks(
    tasks: &mut BTreeMap<Uuid, TaskRecord>,
    projects: &BTreeMap<Uuid, ProjectRecord>,
    now: &UtcTimestamp,
    repairs: &mut ImportRepairStats,
) {
    let project_index = activity_index(projects);
    for task in tasks.values_mut() {
        let Some(project_id) = task.project_id else {
            continue;
        };
        if is_dangling(task.is_active(), project_index.get(&project_id)) {
            task.project_id = None;
            touch(task, now);
            if task.is_active() {
                repairs.tasks_moved_to_inbox += 1;
            }
        }
    }

    // Snapshot parents only after every `project_id` is final: a parent and child that both fell
    // back to the Inbox still share a container and must stay nested.
    let parents: BTreeMap<Uuid, (bool, Option<Uuid>)> = tasks
        .iter()
        .map(|(id, task)| (*id, (task.is_active(), task.project_id)))
        .collect();
    for task in tasks.values_mut() {
        let Some(parent_id) = task.parent_task_id else {
            continue;
        };
        let dangling = match parents.get(&parent_id) {
            None => true,
            Some((parent_is_active, parent_project_id)) => {
                task.is_active() && (!parent_is_active || *parent_project_id != task.project_id)
            }
        };
        if dangling {
            task.parent_task_id = None;
            touch(task, now);
            if task.is_active() {
                repairs.tasks_promoted_to_top_level += 1;
            }
        }
    }
}

/// Re-points links at surviving tags, soft-deletes links whose task or tag is deleted, and
/// collapses redundant active links for the same task and tag.
fn repair_task_tags(
    links: &mut BTreeMap<Uuid, TaskTagRecord>,
    tasks: &BTreeMap<Uuid, TaskRecord>,
    tags: &BTreeMap<Uuid, TagRecord>,
    tag_remap: &BTreeMap<Uuid, Uuid>,
    now: &UtcTimestamp,
    repairs: &mut ImportRepairStats,
) {
    for link in links.values_mut().filter(|link| link.is_active()) {
        if let Some(survivor) = tag_remap.get(&link.tag_id) {
            link.tag_id = *survivor;
            touch(link, now);
        }
        let task_is_active = tasks
            .get(&link.task_id)
            .is_some_and(|task| task.is_active());
        let tag_is_active = tags.get(&link.tag_id).is_some_and(|tag| tag.is_active());
        if !task_is_active || !tag_is_active {
            soft_delete(link, now);
            repairs.task_tags_soft_deleted += 1;
        }
    }

    let mut by_pair: BTreeMap<(Uuid, Uuid), Vec<(UtcTimestamp, Uuid)>> = BTreeMap::new();
    for link in links.values().filter(|link| link.is_active()) {
        by_pair
            .entry((link.task_id, link.tag_id))
            .or_default()
            .push((link.created_at.clone(), link.id));
    }
    for mut group in by_pair.into_values() {
        if group.len() < 2 {
            continue;
        }
        group.sort();
        for (_, redundant) in group.into_iter().skip(1) {
            if let Some(link) = links.get_mut(&redundant) {
                soft_delete(link, now);
                repairs.task_tags_deduplicated += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(raw: &str) -> UtcTimestamp {
        UtcTimestamp::parse(raw).expect("valid test timestamp")
    }

    fn folder(id: u128, parent: Option<u128>, modified_at: &str) -> FolderRecord {
        FolderRecord {
            id: Uuid::from_u128(id),
            title: format!("folder-{id}"),
            parent_folder_id: parent.map(Uuid::from_u128),
            sort_key: "a0".to_string(),
            created_at: ts("2026-01-01T00:00:00.000Z"),
            modified_at: ts(modified_at),
            deleted_at: None,
        }
    }

    fn folder_map(folders: Vec<FolderRecord>) -> BTreeMap<Uuid, FolderRecord> {
        folders.into_iter().map(|f| (f.id, f)).collect()
    }

    #[test]
    fn bump_prefers_now_and_otherwise_advances_by_one_millisecond() {
        let earlier = ts("2026-03-01T10:00:00.000Z");
        let later = ts("2026-03-01T10:00:05.000Z");

        assert_eq!(bump(&earlier, &later), later);
        assert_eq!(bump(&later, &earlier), ts("2026-03-01T10:00:05.001Z"));
        assert_eq!(bump(&later, &later), ts("2026-03-01T10:00:05.001Z"));
    }

    #[test]
    fn bump_saturates_at_the_maximum_supported_timestamp() {
        let max = ts("9999-12-31T23:59:59.999Z");
        assert_eq!(bump(&max, &ts("2026-03-01T10:00:00.000Z")), max);
    }

    #[test]
    fn break_parent_cycles_promotes_only_the_most_recently_modified_member() {
        let now = ts("2026-06-01T00:00:00.000Z");
        // 1 -> 2 -> 3 -> 1 forms a cycle; 4 hangs off it and 5 -> 6 is an unrelated chain.
        let mut rows = folder_map(vec![
            folder(1, Some(2), "2026-05-01T00:00:00.000Z"),
            folder(2, Some(3), "2026-05-03T00:00:00.000Z"),
            folder(3, Some(1), "2026-05-02T00:00:00.000Z"),
            folder(4, Some(1), "2026-05-09T00:00:00.000Z"),
            folder(5, Some(6), "2026-05-09T00:00:00.000Z"),
            folder(6, None, "2026-05-09T00:00:00.000Z"),
        ]);

        assert_eq!(break_parent_cycles(&mut rows, &now), 1);

        let promoted = &rows[&Uuid::from_u128(2)];
        assert_eq!(promoted.parent_folder_id, None);
        assert_eq!(promoted.modified_at, now);
        assert_eq!(
            rows[&Uuid::from_u128(1)].parent_folder_id,
            Some(Uuid::from_u128(2))
        );
        assert_eq!(
            rows[&Uuid::from_u128(3)].parent_folder_id,
            Some(Uuid::from_u128(1))
        );
        assert_eq!(
            rows[&Uuid::from_u128(4)].parent_folder_id,
            Some(Uuid::from_u128(1))
        );
        assert_eq!(
            rows[&Uuid::from_u128(5)].parent_folder_id,
            Some(Uuid::from_u128(6))
        );
        assert_eq!(break_parent_cycles(&mut rows, &now), 0);
    }

    #[test]
    fn break_parent_cycles_ignores_cycles_that_pass_through_a_tombstone() {
        let now = ts("2026-06-01T00:00:00.000Z");
        let mut deleted = folder(2, Some(1), "2026-05-02T00:00:00.000Z");
        deleted.deleted_at = Some(ts("2026-05-02T00:00:00.000Z"));
        let mut rows = folder_map(vec![
            folder(1, Some(2), "2026-05-01T00:00:00.000Z"),
            deleted,
        ]);
        let before = rows.clone();

        assert_eq!(break_parent_cycles(&mut rows, &now), 0);
        assert_eq!(rows, before);
    }

    #[test]
    fn promote_dangling_parents_keeps_tombstones_pointing_at_existing_rows() {
        let now = ts("2026-06-01T00:00:00.000Z");
        let mut deleted_parent = folder(1, None, "2026-05-01T00:00:00.000Z");
        deleted_parent.deleted_at = Some(ts("2026-05-01T00:00:00.000Z"));
        let mut deleted_child = folder(3, Some(1), "2026-05-01T00:00:00.000Z");
        deleted_child.deleted_at = Some(ts("2026-05-01T00:00:00.000Z"));
        let mut orphan_tombstone = folder(4, Some(99), "2026-05-01T00:00:00.000Z");
        orphan_tombstone.deleted_at = Some(ts("2026-05-01T00:00:00.000Z"));
        let mut rows = folder_map(vec![
            deleted_parent,
            folder(2, Some(1), "2026-05-01T00:00:00.000Z"),
            deleted_child,
            orphan_tombstone,
        ]);

        // Only the active child counts as a user-visible promotion.
        assert_eq!(promote_dangling_parents(&mut rows, &now), 1);

        assert_eq!(rows[&Uuid::from_u128(2)].parent_folder_id, None);
        assert_eq!(rows[&Uuid::from_u128(2)].modified_at, now);
        assert_eq!(
            rows[&Uuid::from_u128(3)].parent_folder_id,
            Some(Uuid::from_u128(1))
        );
        assert_eq!(rows[&Uuid::from_u128(4)].parent_folder_id, None);
    }
}
