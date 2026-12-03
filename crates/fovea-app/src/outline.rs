//! Pure in-memory hierarchy helpers for the Projects/Folders and Tags secondary outline sidebars.
//!
//! All tree flattening, breadcrumb resolution, sibling neighbor lookups, and user-facing error
//! formatting run purely over cached in-memory slices with zero SQLite I/O.

use std::collections::{HashMap, HashSet};

use fovea_core::{CoreError, Folder, MAX_HIERARCHY_DEPTH, ProjectSummary, TagSummary};
use uuid::Uuid;

/// Maximum recursion guard when rendering nested folder or tag trees, aligned with `fovea-core`.
const MAX_TREE_DEPTH: usize = MAX_HIERARCHY_DEPTH;

/// Visual row discriminant in the Projects & Folders secondary outline tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectOutlineRowKind {
    Folder {
        folder_id: Uuid,
        has_children: bool,
        collapsed: bool,
        project_count: usize,
    },
    Project {
        project_id: Uuid,
    },
}

/// Flattened display row for the Projects & Folders outline sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectOutlineRow {
    pub depth: usize,
    pub kind: ProjectOutlineRowKind,
}

/// Flattened display row for the Tags outline sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TagOutlineRow {
    pub tag_id: Uuid,
    pub depth: usize,
    pub has_children: bool,
    pub collapsed: bool,
}

/// Flattens cached active folders and projects into deterministic pre-order display rows.
///
/// Within each parent level, folders appear in `sort_key` order (recursively followed by their
/// child folders and child projects when expanded), followed by projects directly in that level.
/// Any item referencing a missing parent folder falls back cleanly to the root level so no
/// project or folder is ever hidden unexpectedly.
pub fn flatten_project_outline(
    folders: &[Folder],
    projects: &[ProjectSummary],
    collapsed_folders: &HashSet<Uuid>,
) -> Vec<ProjectOutlineRow> {
    let active_folder_ids: HashSet<Uuid> = folders.iter().map(|f| f.id).collect();
    let mut child_folders: HashMap<Option<Uuid>, Vec<Uuid>> = HashMap::new();
    for folder in folders {
        let parent = folder
            .parent_folder_id
            .filter(|pid| active_folder_ids.contains(pid) && *pid != folder.id);
        child_folders.entry(parent).or_default().push(folder.id);
    }

    let mut child_projects: HashMap<Option<Uuid>, Vec<Uuid>> = HashMap::new();
    for summary in projects {
        let parent = summary
            .project
            .folder_id
            .filter(|fid| active_folder_ids.contains(fid));
        child_projects
            .entry(parent)
            .or_default()
            .push(summary.project.id);
    }

    let mut project_counts: HashMap<Uuid, usize> = HashMap::with_capacity(folders.len());
    for folder in folders {
        let mut visited = HashSet::new();
        let count =
            count_descendant_projects(folder.id, &child_folders, &child_projects, &mut visited, 0);
        project_counts.insert(folder.id, count);
    }

    let mut rows = Vec::with_capacity(folders.len() + projects.len());
    let mut visited_folders = HashSet::with_capacity(folders.len());
    emit_project_level(
        None,
        0,
        &child_folders,
        &child_projects,
        &project_counts,
        collapsed_folders,
        &mut visited_folders,
        &mut rows,
    );
    rows
}

fn count_descendant_projects(
    folder_id: Uuid,
    child_folders: &HashMap<Option<Uuid>, Vec<Uuid>>,
    child_projects: &HashMap<Option<Uuid>, Vec<Uuid>>,
    visited: &mut HashSet<Uuid>,
    depth: usize,
) -> usize {
    if depth >= MAX_TREE_DEPTH || !visited.insert(folder_id) {
        return 0;
    }
    let mut total = child_projects.get(&Some(folder_id)).map_or(0, Vec::len);
    if let Some(subfolders) = child_folders.get(&Some(folder_id)) {
        for &sub_id in subfolders {
            total += count_descendant_projects(
                sub_id,
                child_folders,
                child_projects,
                visited,
                depth + 1,
            );
        }
    }
    total
}

#[allow(clippy::too_many_arguments)]
fn emit_project_level(
    parent_folder_id: Option<Uuid>,
    depth: usize,
    child_folders: &HashMap<Option<Uuid>, Vec<Uuid>>,
    child_projects: &HashMap<Option<Uuid>, Vec<Uuid>>,
    project_counts: &HashMap<Uuid, usize>,
    collapsed_folders: &HashSet<Uuid>,
    visited_folders: &mut HashSet<Uuid>,
    rows: &mut Vec<ProjectOutlineRow>,
) {
    if depth >= MAX_TREE_DEPTH {
        return;
    }

    if let Some(folder_ids) = child_folders.get(&parent_folder_id) {
        for &fid in folder_ids {
            if !visited_folders.insert(fid) {
                continue;
            }
            let has_subfolders = child_folders
                .get(&Some(fid))
                .is_some_and(|list| !list.is_empty());
            let has_subprojects = child_projects
                .get(&Some(fid))
                .is_some_and(|list| !list.is_empty());
            let has_children = has_subfolders || has_subprojects;
            let collapsed = collapsed_folders.contains(&fid);
            let project_count = project_counts.get(&fid).copied().unwrap_or(0);

            rows.push(ProjectOutlineRow {
                depth,
                kind: ProjectOutlineRowKind::Folder {
                    folder_id: fid,
                    has_children,
                    collapsed,
                    project_count,
                },
            });

            if !collapsed {
                emit_project_level(
                    Some(fid),
                    depth + 1,
                    child_folders,
                    child_projects,
                    project_counts,
                    collapsed_folders,
                    visited_folders,
                    rows,
                );
            }
        }
    }

    if let Some(project_ids) = child_projects.get(&parent_folder_id) {
        for &pid in project_ids {
            rows.push(ProjectOutlineRow {
                depth,
                kind: ProjectOutlineRowKind::Project { project_id: pid },
            });
        }
    }
}

/// Flattens cached tags into a deterministic hierarchical pre-order display list.
///
/// Any tag whose `parent_tag_id` is absent from `tags` falls back to root level so tags are never
/// dropped when filtering or mutating parent nodes.
pub fn flatten_tag_outline(
    tags: &[TagSummary],
    collapsed_tags: &HashSet<Uuid>,
) -> Vec<TagOutlineRow> {
    let present_ids: HashSet<Uuid> = tags.iter().map(|s| s.tag.id).collect();
    let mut children_map: HashMap<Option<Uuid>, Vec<Uuid>> = HashMap::new();
    for summary in tags {
        let parent = summary
            .tag
            .parent_tag_id
            .filter(|pid| present_ids.contains(pid) && *pid != summary.tag.id);
        children_map.entry(parent).or_default().push(summary.tag.id);
    }

    let mut rows = Vec::with_capacity(tags.len());
    let mut visited = HashSet::with_capacity(tags.len());
    emit_tag_level(
        None,
        0,
        &children_map,
        collapsed_tags,
        &mut visited,
        &mut rows,
    );
    rows
}

fn emit_tag_level(
    parent_tag_id: Option<Uuid>,
    depth: usize,
    children_map: &HashMap<Option<Uuid>, Vec<Uuid>>,
    collapsed_tags: &HashSet<Uuid>,
    visited: &mut HashSet<Uuid>,
    rows: &mut Vec<TagOutlineRow>,
) {
    if depth >= MAX_TREE_DEPTH {
        return;
    }
    if let Some(tag_ids) = children_map.get(&parent_tag_id) {
        for &tid in tag_ids {
            if !visited.insert(tid) {
                continue;
            }
            let has_children = children_map
                .get(&Some(tid))
                .is_some_and(|list| !list.is_empty());
            let collapsed = collapsed_tags.contains(&tid);
            rows.push(TagOutlineRow {
                tag_id: tid,
                depth,
                has_children,
                collapsed,
            });
            if !collapsed {
                emit_tag_level(
                    Some(tid),
                    depth + 1,
                    children_map,
                    collapsed_tags,
                    visited,
                    rows,
                );
            }
        }
    }
}

/// Resolves the root-to-leaf folder breadcrumb titles for `folder_id`.
pub fn folder_breadcrumb_path(folders: &[Folder], folder_id: Option<Uuid>) -> Vec<String> {
    let Some(start_id) = folder_id else {
        return Vec::new();
    };
    let by_id: HashMap<Uuid, &Folder> = folders.iter().map(|f| (f.id, f)).collect();
    let mut parts = Vec::new();
    let mut visited = HashSet::new();
    let mut cursor = Some(start_id);
    while let Some(id) = cursor {
        if parts.len() >= MAX_TREE_DEPTH || !visited.insert(id) {
            break;
        }
        let Some(folder) = by_id.get(&id) else {
            break;
        };
        parts.push(folder.title.clone());
        cursor = folder.parent_folder_id;
    }
    parts.reverse();
    parts
}

/// Resolves the ancestor-to-parent breadcrumb titles for a nested tag (excluding the tag itself).
pub fn tag_ancestor_breadcrumb_path(tags: &[TagSummary], tag_id: Uuid) -> Vec<String> {
    let by_id: HashMap<Uuid, &TagSummary> = tags.iter().map(|s| (s.tag.id, s)).collect();
    let Some(start) = by_id.get(&tag_id) else {
        return Vec::new();
    };
    let mut parts = Vec::new();
    let mut visited = HashSet::from([tag_id]);
    let mut cursor = start.tag.parent_tag_id;
    while let Some(id) = cursor {
        if parts.len() >= MAX_TREE_DEPTH || !visited.insert(id) {
            break;
        }
        let Some(summary) = by_id.get(&id) else {
            break;
        };
        parts.push(summary.tag.title.clone());
        cursor = summary.tag.parent_tag_id;
    }
    parts.reverse();
    parts
}

/// Returns `(previous_sibling, next_sibling)` for a folder sharing the same `parent_folder_id`.
pub fn folder_sibling_neighbors(folders: &[Folder], id: Uuid) -> (Option<Uuid>, Option<Uuid>) {
    let Some(target) = folders.iter().find(|f| f.id == id) else {
        return (None, None);
    };
    let siblings: Vec<Uuid> = folders
        .iter()
        .filter(|f| f.parent_folder_id == target.parent_folder_id)
        .map(|f| f.id)
        .collect();
    sibling_neighbors_in(&siblings, id)
}

/// Returns `(previous_sibling, next_sibling)` for a project sharing the same `folder_id`.
pub fn project_sibling_neighbors(
    projects: &[ProjectSummary],
    id: Uuid,
) -> (Option<Uuid>, Option<Uuid>) {
    let Some(target) = projects.iter().find(|s| s.project.id == id) else {
        return (None, None);
    };
    let siblings: Vec<Uuid> = projects
        .iter()
        .filter(|s| s.project.folder_id == target.project.folder_id)
        .map(|s| s.project.id)
        .collect();
    sibling_neighbors_in(&siblings, id)
}

/// Returns `(previous_sibling, next_sibling)` for a tag sharing the same `parent_tag_id`.
pub fn tag_sibling_neighbors(tags: &[TagSummary], id: Uuid) -> (Option<Uuid>, Option<Uuid>) {
    let Some(target) = tags.iter().find(|s| s.tag.id == id) else {
        return (None, None);
    };
    let siblings: Vec<Uuid> = tags
        .iter()
        .filter(|s| s.tag.parent_tag_id == target.tag.parent_tag_id)
        .map(|s| s.tag.id)
        .collect();
    sibling_neighbors_in(&siblings, id)
}

fn sibling_neighbors_in(siblings: &[Uuid], id: Uuid) -> (Option<Uuid>, Option<Uuid>) {
    let Some(idx) = siblings.iter().position(|&item| item == id) else {
        return (None, None);
    };
    let prev = idx.checked_sub(1).map(|i| siblings[i]);
    let next = siblings.get(idx + 1).copied();
    (prev, next)
}

/// Translates common `fovea-core` validation errors into concise, friendly Chinese feedback
/// suitable for inline UI alerts without ever panicking.
pub fn format_core_error(err: &CoreError) -> String {
    match err {
        CoreError::Validation(msg) => {
            if let Some(rest) = msg.strip_prefix("tag '")
                && let Some(title) = rest.strip_suffix("' already exists")
            {
                return format!("标签「{title}」已存在，请更换其他名称。");
            }
            if msg.contains("title must not be empty") {
                return "名称不能为空，请输入有效标题。".to_string();
            }
            if msg.contains("cannot be its own parent") || msg.contains("cycle detected") {
                return "层级关系无效：不能将节点移动到自身或其子节点下。".to_string();
            }
            if msg.contains("hierarchy depth exceeds maximum") {
                return format!("层级深度超出上限（最多支持 {MAX_TREE_DEPTH} 层）。");
            }
            msg.clone()
        }
        CoreError::NotFound(entity) => format!("未找到目标对象（{entity}），请刷新后重试。"),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use fovea_core::{CoreError, CreateFolderInput, CreateProjectInput, CreateTagInput, Storage};

    use super::{
        ProjectOutlineRowKind, flatten_project_outline, flatten_tag_outline,
        folder_breadcrumb_path, folder_sibling_neighbors, format_core_error,
        project_sibling_neighbors, tag_ancestor_breadcrumb_path, tag_sibling_neighbors,
    };

    #[test]
    fn flattens_nested_folders_projects_and_respects_collapse_state() {
        let mut storage = Storage::open_in_memory().unwrap();
        let work = storage
            .create_folder(CreateFolderInput {
                title: "工作".to_string(),
                ..CreateFolderInput::default()
            })
            .unwrap();
        let q4 = storage
            .create_folder(CreateFolderInput {
                title: "Q4 冲刺".to_string(),
                parent_folder_id: Some(work.id),
                ..CreateFolderInput::default()
            })
            .unwrap();
        let p_nested = storage
            .create_project(CreateProjectInput {
                title: "桌面端发布".to_string(),
                folder_id: Some(q4.id),
                ..CreateProjectInput::default()
            })
            .unwrap();
        let p_root = storage
            .create_project(CreateProjectInput {
                title: "个人杂项".to_string(),
                ..CreateProjectInput::default()
            })
            .unwrap();

        let folders = storage.list_active_folders().unwrap();
        let projects = storage.list_projects(false).unwrap();

        let expanded = flatten_project_outline(&folders, &projects, &HashSet::new());
        assert_eq!(expanded.len(), 4);
        assert_eq!(expanded[0].depth, 0);
        assert_eq!(
            expanded[0].kind,
            ProjectOutlineRowKind::Folder {
                folder_id: work.id,
                has_children: true,
                collapsed: false,
                project_count: 1,
            }
        );
        assert_eq!(expanded[1].depth, 1);
        assert_eq!(expanded[2].depth, 2);
        assert_eq!(
            expanded[2].kind,
            ProjectOutlineRowKind::Project {
                project_id: p_nested.id
            }
        );
        assert_eq!(expanded[3].depth, 0);
        assert_eq!(
            expanded[3].kind,
            ProjectOutlineRowKind::Project {
                project_id: p_root.id
            }
        );

        let collapsed = flatten_project_outline(&folders, &projects, &HashSet::from([work.id]));
        assert_eq!(collapsed.len(), 2);
        assert_eq!(
            collapsed[0].kind,
            ProjectOutlineRowKind::Folder {
                folder_id: work.id,
                has_children: true,
                collapsed: true,
                project_count: 1,
            }
        );
        assert_eq!(
            collapsed[1].kind,
            ProjectOutlineRowKind::Project {
                project_id: p_root.id
            }
        );

        assert_eq!(
            folder_breadcrumb_path(&folders, Some(q4.id)),
            vec!["工作".to_string(), "Q4 冲刺".to_string()]
        );
        assert!(folder_breadcrumb_path(&folders, None).is_empty());
    }

    #[test]
    fn flattens_tag_hierarchy_computes_breadcrumbs_and_sibling_neighbors() {
        let mut storage = Storage::open_in_memory().unwrap();
        let place = storage
            .create_tag(CreateTagInput {
                title: "地点".to_string(),
                ..CreateTagInput::default()
            })
            .unwrap();
        let office = storage
            .create_tag(CreateTagInput {
                title: "办公室".to_string(),
                parent_tag_id: Some(place.id),
                ..CreateTagInput::default()
            })
            .unwrap();
        let energy = storage
            .create_tag(CreateTagInput {
                title: "高精力".to_string(),
                ..CreateTagInput::default()
            })
            .unwrap();

        let tags = storage.list_tags(true).unwrap();
        let rows = flatten_tag_outline(&tags, &HashSet::new());
        assert_eq!(rows.len(), 3);
        assert_eq!(
            (rows[0].tag_id, rows[0].depth, rows[0].has_children),
            (place.id, 0, true)
        );
        assert_eq!(
            (rows[1].tag_id, rows[1].depth, rows[1].has_children),
            (office.id, 1, false)
        );
        assert_eq!(
            (rows[2].tag_id, rows[2].depth, rows[2].has_children),
            (energy.id, 0, false)
        );

        assert_eq!(
            tag_ancestor_breadcrumb_path(&tags, office.id),
            vec!["地点".to_string()]
        );
        assert_eq!(
            tag_sibling_neighbors(&tags, place.id),
            (None, Some(energy.id))
        );
        assert_eq!(
            tag_sibling_neighbors(&tags, energy.id),
            (Some(place.id), None)
        );
        assert_eq!(tag_sibling_neighbors(&tags, office.id), (None, None));
    }

    #[test]
    fn computes_folder_and_project_siblings_and_formats_duplicate_tag_error() {
        let mut storage = Storage::open_in_memory().unwrap();
        let f1 = storage
            .create_folder(CreateFolderInput {
                title: "目录一".to_string(),
                ..CreateFolderInput::default()
            })
            .unwrap();
        let f2 = storage
            .create_folder(CreateFolderInput {
                title: "目录二".to_string(),
                ..CreateFolderInput::default()
            })
            .unwrap();
        let p1 = storage
            .create_project(CreateProjectInput {
                title: "项目一".to_string(),
                folder_id: Some(f1.id),
                ..CreateProjectInput::default()
            })
            .unwrap();
        let p2 = storage
            .create_project(CreateProjectInput {
                title: "项目二".to_string(),
                folder_id: Some(f1.id),
                ..CreateProjectInput::default()
            })
            .unwrap();

        let folders = storage.list_active_folders().unwrap();
        let projects = storage.list_projects(false).unwrap();
        assert_eq!(
            folder_sibling_neighbors(&folders, f1.id),
            (None, Some(f2.id))
        );
        assert_eq!(
            folder_sibling_neighbors(&folders, f2.id),
            (Some(f1.id), None)
        );
        assert_eq!(
            project_sibling_neighbors(&projects, p1.id),
            (None, Some(p2.id))
        );
        assert_eq!(
            project_sibling_neighbors(&projects, p2.id),
            (Some(p1.id), None)
        );

        let dup = CoreError::Validation("tag '办公室' already exists".to_string());
        assert_eq!(
            format_core_error(&dup),
            "标签「办公室」已存在，请更换其他名称。"
        );
    }
}
