//! Global Undo / Redo engine, focus anti-hijacking shortcut router, and non-blocking bottom
//! feedback toast (`OPT-01`).
//!
//! This module is intentionally decoupled from `FoveaApp` shell internals so it can be unit-tested
//! directly against `fovea-core`'s transactional snapshot primitives and rendered headlessly with
//! `cpui::Offscreen`.
//!
//! # Zero-Idle-Repaint Guarantee
//!
//! [`UndoToastState`] and [`render_undo_toast`] **never** call `ui.request_repaint()` while a
//! toast is statically displayed. Expiration is checked lazily against the caller-supplied
//! `now: Instant` on subsequent UI passes (or woken once by the desktop shell's timer guard),
//! keeping 30-frame idle steady-state runs strictly at `repaint == false`.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use cpui::accesskit::Role;
use cpui::{
    Color, CursorIcon, Font, FontWeight, IconName, Key, KeyCode, Place, Rect, Shortcut, Ui,
};
use fovea_core::{
    ConvertProjectToTaskUndoSnapshot, ConvertTaskToProjectUndoSnapshot, CoreResult,
    DuplicateProjectUndoSnapshot, DuplicateTaskUndoSnapshot, Folder, FolderSubtreeSnapshot,
    PerspectiveUndoSnapshot, Project, ProjectSubtreeSnapshot, SortOrderSnapshot, Storage, Tag,
    TagSubtreeSnapshot, TaskCompletionUndoSnapshot, TaskStatusChangeResult, TaskSubtreeSnapshot,
    TaskUndoSnapshot,
};
use uuid::Uuid;

use crate::theme::Palette;
use crate::widgets::{canvas_activated, focusable_button_canvas};

/// Default bounded capacity of [`UndoStack`] (evicting the oldest step once exceeded).
pub const MAX_UNDO_STEPS: usize = 50;

/// Default display lifetime of the bottom non-blocking undo feedback toast (3.5 seconds).
pub const DEFAULT_UNDO_TOAST_DURATION: Duration = Duration::from_millis(3500);

const TOAST_HEIGHT: f32 = 40.0;
const TOAST_MIN_WIDTH: f32 = 240.0;
const TOAST_MAX_WIDTH: f32 = 460.0;
const TOAST_BOTTOM_MARGIN: f32 = 22.0;

// ---------------------------------------------------------------------------
// 1. Focus Hints & Reversible Operations
// ---------------------------------------------------------------------------

/// Suggested selection / focus target returned after an Undo or Redo operation so the host shell
/// can restore cursor context smoothly.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UndoFocusHint {
    pub task_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    pub folder_id: Option<Uuid>,
    pub tag_id: Option<Uuid>,
    pub perspective_id: Option<Uuid>,
}

impl UndoFocusHint {
    /// Focus hint targeting a single task (and optionally its owning project).
    pub const fn task(task_id: Uuid, project_id: Option<Uuid>) -> Self {
        Self {
            task_id: Some(task_id),
            project_id,
            folder_id: None,
            tag_id: None,
            perspective_id: None,
        }
    }

    /// Focus hint targeting a project.
    pub const fn project(project_id: Uuid) -> Self {
        Self {
            task_id: None,
            project_id: Some(project_id),
            folder_id: None,
            tag_id: None,
            perspective_id: None,
        }
    }

    /// Focus hint targeting a folder.
    pub const fn folder(folder_id: Uuid) -> Self {
        Self {
            task_id: None,
            project_id: None,
            folder_id: Some(folder_id),
            tag_id: None,
            perspective_id: None,
        }
    }

    /// Focus hint targeting a tag.
    pub const fn tag(tag_id: Uuid) -> Self {
        Self {
            task_id: None,
            project_id: None,
            folder_id: None,
            tag_id: Some(tag_id),
            perspective_id: None,
        }
    }

    /// Focus hint targeting a custom perspective.
    pub const fn perspective(perspective_id: Uuid) -> Self {
        Self {
            task_id: None,
            project_id: None,
            folder_id: None,
            tag_id: None,
            perspective_id: Some(perspective_id),
        }
    }

    /// Returns `true` when no focus target field is populated.
    pub const fn is_empty(&self) -> bool {
        self.task_id.is_none()
            && self.project_id.is_none()
            && self.folder_id.is_none()
            && self.tag_id.is_none()
            && self.perspective_id.is_none()
    }
}

/// Forward / inverse database mutation payload backed by `fovea-core`'s lossless transactional
/// snapshot primitives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoOperation {
    /// Task creation: undo soft-deletes the created task subtree; redo resurrects it.
    CreateTask { created: TaskSubtreeSnapshot },
    /// Task (or action group subtree) deletion: undo resurrects `deleted`; redo soft-deletes it.
    DeleteTaskSubtree { deleted: TaskSubtreeSnapshot },
    /// Single-task attribute or tag edit.
    UpdateTask {
        before: Box<TaskUndoSnapshot>,
        after: Box<TaskUndoSnapshot>,
    },
    /// Multi-task subtree edit (e.g. moving an action group across projects).
    UpdateTaskSubtree {
        before: TaskSubtreeSnapshot,
        after: TaskSubtreeSnapshot,
    },
    /// Task status transition (complete / drop / reopen / repeat-skip), atomically rolling back
    /// untouched repeat successors and `F-24` auto-completed projects.
    TaskCompletion {
        snapshot: Box<TaskCompletionUndoSnapshot>,
    },
    /// Project creation: undo soft-deletes; redo resurrects.
    CreateProject {
        created: Box<ProjectSubtreeSnapshot>,
    },
    /// Project attribute/status/review edit.
    UpdateProject {
        before: Box<Project>,
        after: Box<Project>,
    },
    /// Project deletion (with cascaded tasks & `task_tags`): undo resurrects the whole subtree.
    DeleteProjectSubtree {
        deleted: Box<ProjectSubtreeSnapshot>,
    },
    /// Folder creation: undo soft-deletes; redo resurrects.
    CreateFolder { created: FolderSubtreeSnapshot },
    /// Folder rename / reparent edit.
    UpdateFolder { before: Folder, after: Folder },
    /// Folder deletion (promoting child folders & projects): undo restores folder & children.
    DeleteFolderSubtree { deleted: FolderSubtreeSnapshot },
    /// Tag creation: undo soft-deletes; redo resurrects.
    CreateTag { created: TagSubtreeSnapshot },
    /// Tag rename / reparent / status edit.
    UpdateTag { before: Tag, after: Tag },
    /// Tag deletion (promoting child tags & soft-deleting `task_tags`): undo restores all.
    DeleteTagSubtree { deleted: TagSubtreeSnapshot },
    /// Custom perspective creation.
    CreatePerspective { created: PerspectiveUndoSnapshot },
    /// Custom perspective edit.
    UpdatePerspective {
        before: PerspectiveUndoSnapshot,
        after: PerspectiveUndoSnapshot,
    },
    /// Custom perspective deletion.
    DeletePerspective { deleted: PerspectiveUndoSnapshot },
    /// Batch order and/or container-parent transition (drag reorder, cross-project drop, indent,
    /// outdent).
    SortOrderChange {
        before: SortOrderSnapshot,
        after: SortOrderSnapshot,
        focus: UndoFocusHint,
    },
    /// Task or action-group subtree duplication (`OPT-18`): undo soft-deletes the duplicated
    /// subtree (and reverts any tie-rebalanced sibling keys); redo resurrects it.
    DuplicateTaskSubtree {
        snapshot: Box<DuplicateTaskUndoSnapshot>,
    },
    /// Project (or template project) duplication (`OPT-18`): undo soft-deletes the duplicated
    /// project and all cloned tasks; redo resurrects them.
    DuplicateProject {
        snapshot: Box<DuplicateProjectUndoSnapshot>,
    },
    /// Task / action-group promotion into a project (`OPT-19`): undo restores the original task
    /// subtree with exact IDs/tags/`sort_key`s and soft-deletes the created project; redo reapplies.
    ConvertTaskToProject {
        snapshot: Box<ConvertTaskToProjectUndoSnapshot>,
    },
    /// Project demotion into an action-group task (`OPT-19`): undo restores the original project
    /// and its tasks and soft-deletes the created action-group wrapper task; redo reapplies.
    ConvertProjectToActionGroup {
        snapshot: Box<ConvertProjectToTaskUndoSnapshot>,
    },
    /// Compound multi-step operation (undo executes in reverse order; redo executes in order).
    Batch {
        operations: Vec<UndoOperation>,
        focus: UndoFocusHint,
    },
}

impl UndoOperation {
    /// Returns the total number of atomic leaf operations contained in this operation
    /// (`1` for single operations; recursive leaf sum for [`Self::Batch`]).
    pub fn operation_count(&self) -> usize {
        match self {
            Self::Batch { operations, .. } => operations.iter().map(Self::operation_count).sum(),
            _ => 1,
        }
    }

    /// Applies the inverse (Undo) transformation to `storage` and returns a suggested focus hint.
    pub fn apply_undo(&self, storage: &mut Storage) -> CoreResult<UndoFocusHint> {
        match self {
            Self::CreateTask { created } => {
                storage.soft_delete_task_subtree_snapshot(created)?;
                let project_id = created.tasks.first().and_then(|t| t.task.project_id);
                Ok(UndoFocusHint {
                    project_id,
                    ..UndoFocusHint::default()
                })
            }
            Self::DeleteTaskSubtree { deleted } => {
                let root = storage.restore_task_subtree_snapshot(deleted)?;
                Ok(UndoFocusHint::task(root.id, root.project_id))
            }
            Self::UpdateTask { before, .. } => {
                let restored = storage.restore_task_snapshot(before)?;
                Ok(UndoFocusHint::task(restored.id, restored.project_id))
            }
            Self::UpdateTaskSubtree { before, .. } => {
                let root = storage.restore_task_subtree_snapshot(before)?;
                Ok(UndoFocusHint::task(root.id, root.project_id))
            }
            Self::TaskCompletion { snapshot } => {
                let out = storage.undo_task_completion(snapshot)?;
                Ok(UndoFocusHint::task(out.task.id, out.task.project_id))
            }
            Self::CreateProject { created } => {
                let _ = storage.soft_delete_project(created.project.id);
                Ok(UndoFocusHint {
                    folder_id: created.project.folder_id,
                    ..UndoFocusHint::default()
                })
            }
            Self::UpdateProject { before, .. } => {
                let restored = storage.restore_project_snapshot(before)?;
                Ok(UndoFocusHint::project(restored.id))
            }
            Self::DeleteProjectSubtree { deleted } => {
                let restored = storage.restore_project_subtree_snapshot(deleted)?;
                Ok(UndoFocusHint::project(restored.id))
            }
            Self::CreateFolder { created } => {
                let _ = storage.soft_delete_folder(created.folder.id);
                Ok(UndoFocusHint {
                    folder_id: created.folder.parent_folder_id,
                    ..UndoFocusHint::default()
                })
            }
            Self::UpdateFolder { before, .. } => {
                let restored = storage.restore_folder_snapshot(before)?;
                Ok(UndoFocusHint::folder(restored.id))
            }
            Self::DeleteFolderSubtree { deleted } => {
                let restored = storage.restore_folder_subtree_snapshot(deleted)?;
                Ok(UndoFocusHint::folder(restored.id))
            }
            Self::CreateTag { created } => {
                let _ = storage.soft_delete_tag(created.tag.id);
                Ok(UndoFocusHint {
                    tag_id: created.tag.parent_tag_id,
                    ..UndoFocusHint::default()
                })
            }
            Self::UpdateTag { before, .. } => {
                let restored = storage.restore_tag_snapshot(before)?;
                Ok(UndoFocusHint::tag(restored.id))
            }
            Self::DeleteTagSubtree { deleted } => {
                let restored = storage.restore_tag_subtree_snapshot(deleted)?;
                Ok(UndoFocusHint::tag(restored.id))
            }
            Self::CreatePerspective { created } => {
                let _ = storage.soft_delete_perspective(created.perspective.id);
                Ok(UndoFocusHint::default())
            }
            Self::UpdatePerspective { before, .. } => {
                let restored = storage.restore_perspective_snapshot(before)?;
                Ok(UndoFocusHint::perspective(restored.id))
            }
            Self::DeletePerspective { deleted } => {
                let restored = storage.restore_perspective_snapshot(deleted)?;
                Ok(UndoFocusHint::perspective(restored.id))
            }
            Self::SortOrderChange { before, focus, .. } => {
                let _ = storage.restore_sort_order_snapshot(before)?;
                Ok(focus.clone())
            }
            Self::DuplicateTaskSubtree { snapshot } => {
                storage.undo_duplicate_task(snapshot)?;
                let project_id = snapshot
                    .duplicated_subtree
                    .tasks
                    .first()
                    .and_then(|t| t.task.project_id);
                Ok(UndoFocusHint::task(snapshot.source_task_id, project_id))
            }
            Self::DuplicateProject { snapshot } => {
                storage.undo_duplicate_project(snapshot)?;
                Ok(UndoFocusHint::project(snapshot.source_project_id))
            }
            Self::ConvertTaskToProject { snapshot } => {
                let restored = storage.undo_convert_task_to_project(snapshot)?;
                Ok(UndoFocusHint::task(restored.id, restored.project_id))
            }
            Self::ConvertProjectToActionGroup { snapshot } => {
                let restored = storage.undo_convert_project_to_action_group(snapshot)?;
                Ok(UndoFocusHint::project(restored.id))
            }
            Self::Batch { operations, focus } => {
                let mut undone_indices: Vec<usize> = Vec::with_capacity(operations.len());
                let mut fallback_focus = UndoFocusHint::default();
                for (idx, op) in operations.iter().enumerate().rev() {
                    match op.apply_undo(storage) {
                        Ok(sub_focus) => {
                            undone_indices.push(idx);
                            if !sub_focus.is_empty() {
                                fallback_focus = sub_focus;
                            }
                        }
                        Err(err) => {
                            // Best-effort rollback of already-undone sub-operations in forward
                            // order so a mid-batch storage failure never leaves partial state.
                            for &rollback_idx in undone_indices.iter().rev() {
                                let _ = operations[rollback_idx].apply_redo(storage);
                            }
                            return Err(err);
                        }
                    }
                }
                if focus.is_empty() {
                    Ok(fallback_focus)
                } else {
                    Ok(focus.clone())
                }
            }
        }
    }

    /// Reapplies the forward (Redo) transformation to `storage` and returns a suggested focus hint.
    pub fn apply_redo(&self, storage: &mut Storage) -> CoreResult<UndoFocusHint> {
        match self {
            Self::CreateTask { created } => {
                let root = storage.restore_task_subtree_snapshot(created)?;
                Ok(UndoFocusHint::task(root.id, root.project_id))
            }
            Self::DeleteTaskSubtree { deleted } => {
                storage.soft_delete_task_subtree_snapshot(deleted)?;
                let project_id = deleted.tasks.first().and_then(|t| t.task.project_id);
                Ok(UndoFocusHint {
                    project_id,
                    ..UndoFocusHint::default()
                })
            }
            Self::UpdateTask { after, .. } => {
                let restored = storage.restore_task_snapshot(after)?;
                Ok(UndoFocusHint::task(restored.id, restored.project_id))
            }
            Self::UpdateTaskSubtree { after, .. } => {
                let root = storage.restore_task_subtree_snapshot(after)?;
                Ok(UndoFocusHint::task(root.id, root.project_id))
            }
            Self::TaskCompletion { snapshot } => {
                let out = storage.redo_task_completion(snapshot)?;
                let focus_task_id = out.restored_spawned_task_id.unwrap_or(out.task.id);
                Ok(UndoFocusHint::task(focus_task_id, out.task.project_id))
            }
            Self::CreateProject { created } => {
                let restored = storage.restore_project_subtree_snapshot(created)?;
                Ok(UndoFocusHint::project(restored.id))
            }
            Self::UpdateProject { after, .. } => {
                let restored = storage.restore_project_snapshot(after)?;
                Ok(UndoFocusHint::project(restored.id))
            }
            Self::DeleteProjectSubtree { deleted } => {
                let _ = storage.soft_delete_project(deleted.project.id);
                Ok(UndoFocusHint {
                    folder_id: deleted.project.folder_id,
                    ..UndoFocusHint::default()
                })
            }
            Self::CreateFolder { created } => {
                let restored = storage.restore_folder_subtree_snapshot(created)?;
                Ok(UndoFocusHint::folder(restored.id))
            }
            Self::UpdateFolder { after, .. } => {
                let restored = storage.restore_folder_snapshot(after)?;
                Ok(UndoFocusHint::folder(restored.id))
            }
            Self::DeleteFolderSubtree { deleted } => {
                let _ = storage.soft_delete_folder(deleted.folder.id);
                Ok(UndoFocusHint {
                    folder_id: deleted.folder.parent_folder_id,
                    ..UndoFocusHint::default()
                })
            }
            Self::CreateTag { created } => {
                let restored = storage.restore_tag_subtree_snapshot(created)?;
                Ok(UndoFocusHint::tag(restored.id))
            }
            Self::UpdateTag { after, .. } => {
                let restored = storage.restore_tag_snapshot(after)?;
                Ok(UndoFocusHint::tag(restored.id))
            }
            Self::DeleteTagSubtree { deleted } => {
                let _ = storage.soft_delete_tag(deleted.tag.id);
                Ok(UndoFocusHint {
                    tag_id: deleted.tag.parent_tag_id,
                    ..UndoFocusHint::default()
                })
            }
            Self::CreatePerspective { created } => {
                let restored = storage.restore_perspective_snapshot(created)?;
                Ok(UndoFocusHint::perspective(restored.id))
            }
            Self::UpdatePerspective { after, .. } => {
                let restored = storage.restore_perspective_snapshot(after)?;
                Ok(UndoFocusHint::perspective(restored.id))
            }
            Self::DeletePerspective { deleted } => {
                let _ = storage.soft_delete_perspective(deleted.perspective.id);
                Ok(UndoFocusHint::default())
            }
            Self::SortOrderChange { after, focus, .. } => {
                let _ = storage.restore_sort_order_snapshot(after)?;
                Ok(focus.clone())
            }
            Self::DuplicateTaskSubtree { snapshot } => {
                let restored = storage.redo_duplicate_task(snapshot)?;
                Ok(UndoFocusHint::task(restored.id, restored.project_id))
            }
            Self::DuplicateProject { snapshot } => {
                let restored = storage.redo_duplicate_project(snapshot)?;
                Ok(UndoFocusHint::project(restored.id))
            }
            Self::ConvertTaskToProject { snapshot } => {
                let restored = storage.redo_convert_task_to_project(snapshot)?;
                Ok(UndoFocusHint::project(restored.id))
            }
            Self::ConvertProjectToActionGroup { snapshot } => {
                let restored = storage.redo_convert_project_to_action_group(snapshot)?;
                Ok(UndoFocusHint::task(restored.id, restored.project_id))
            }
            Self::Batch { operations, focus } => {
                let mut redone_count = 0usize;
                let mut fallback_focus = UndoFocusHint::default();
                for op in operations {
                    match op.apply_redo(storage) {
                        Ok(sub_focus) => {
                            redone_count += 1;
                            if !sub_focus.is_empty() {
                                fallback_focus = sub_focus;
                            }
                        }
                        Err(err) => {
                            // Best-effort rollback of already-redone sub-operations in reverse
                            // order so a mid-batch storage failure never leaves partial state.
                            for rollback_op in operations[..redone_count].iter().rev() {
                                let _ = rollback_op.apply_undo(storage);
                            }
                            return Err(err);
                        }
                    }
                }
                if focus.is_empty() {
                    Ok(fallback_focus)
                } else {
                    Ok(focus.clone())
                }
            }
        }
    }
}

/// A single human-labeled reversible command stored in [`UndoStack`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoEntry {
    /// Human-readable Chinese description (e.g. `"完成任务「买牛奶」"`, `"删除任务「周报」"`).
    pub label: String,
    /// Forward/inverse mutation payload.
    pub operation: UndoOperation,
}

impl UndoEntry {
    /// Creates a new [`UndoEntry`].
    pub fn new(label: impl Into<String>, operation: UndoOperation) -> Self {
        Self {
            label: label.into(),
            operation,
        }
    }

    /// Executes the inverse (Undo) database transformation for this entry.
    pub fn apply_undo(&self, storage: &mut Storage) -> CoreResult<UndoFocusHint> {
        self.operation.apply_undo(storage)
    }

    /// Executes the forward (Redo) database transformation for this entry.
    pub fn apply_redo(&self, storage: &mut Storage) -> CoreResult<UndoFocusHint> {
        self.operation.apply_redo(storage)
    }
}

/// Outcome returned by [`UndoStack::undo`] and [`UndoStack::redo`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoApplied {
    /// Label of the entry that was just undone or redone.
    pub label: String,
    /// Focus hint suggesting which entity the host UI should highlight/select.
    pub focus: UndoFocusHint,
}

// ---------------------------------------------------------------------------
// 2. Bounded UndoStack & Recording Helpers
// ---------------------------------------------------------------------------

/// Bounded in-memory command history stack supporting Undo (`Ctrl+Z`) and Redo
/// (`Ctrl+Y` / `Ctrl+Shift+Z`).
#[derive(Debug, Clone)]
pub struct UndoStack {
    max_steps: usize,
    undo_entries: VecDeque<UndoEntry>,
    redo_entries: Vec<UndoEntry>,
}

impl Default for UndoStack {
    fn default() -> Self {
        Self::new()
    }
}

impl UndoStack {
    /// Creates an empty [`UndoStack`] with the default [`MAX_UNDO_STEPS`] (`50`) capacity.
    pub fn new() -> Self {
        Self::with_capacity(MAX_UNDO_STEPS)
    }

    /// Creates an empty [`UndoStack`] bounded to `max_steps` (minimum `1`).
    pub fn with_capacity(max_steps: usize) -> Self {
        let bounded = max_steps.max(1);
        Self {
            max_steps: bounded,
            undo_entries: VecDeque::with_capacity(bounded),
            redo_entries: Vec::new(),
        }
    }

    /// Returns the maximum number of undo steps retained by this stack.
    pub const fn max_steps(&self) -> usize {
        self.max_steps
    }

    /// Pushes a newly committed user operation onto the undo stack, clearing any pending redo
    /// branch and evicting the oldest entry if the stack exceeds `max_steps`.
    pub fn push(&mut self, entry: UndoEntry) {
        self.redo_entries.clear();
        self.undo_entries.push_back(entry);
        while self.undo_entries.len() > self.max_steps {
            self.undo_entries.pop_front();
        }
    }

    /// Returns `true` if at least one operation can be undone.
    pub fn can_undo(&self) -> bool {
        !self.undo_entries.is_empty()
    }

    /// Returns `true` if at least one undone operation can be redone.
    pub fn can_redo(&self) -> bool {
        !self.redo_entries.is_empty()
    }

    /// Number of operations currently available to undo.
    pub fn undo_len(&self) -> usize {
        self.undo_entries.len()
    }

    /// Number of operations currently available to redo.
    pub fn redo_len(&self) -> usize {
        self.redo_entries.len()
    }

    /// Label of the next operation that [`UndoStack::undo`] would revert.
    pub fn peek_undo_label(&self) -> Option<&str> {
        self.undo_entries.back().map(|e| e.label.as_str())
    }

    /// Label of the next operation that [`UndoStack::redo`] would reapply.
    pub fn peek_redo_label(&self) -> Option<&str> {
        self.redo_entries.last().map(|e| e.label.as_str())
    }

    /// Clears both undo and redo history (for example after a full database import/reset).
    pub fn clear(&mut self) {
        self.undo_entries.clear();
        self.redo_entries.clear();
    }

    /// Undoes the most recent operation against `storage`.
    ///
    /// If the database restoration returns an error, the entry is preserved on `undo_entries` so
    /// no history is silently dropped.
    pub fn undo(&mut self, storage: &mut Storage) -> CoreResult<Option<UndoApplied>> {
        let Some(entry) = self.undo_entries.pop_back() else {
            return Ok(None);
        };
        match entry.apply_undo(storage) {
            Ok(focus) => {
                let label = entry.label.clone();
                self.redo_entries.push(entry);
                Ok(Some(UndoApplied { label, focus }))
            }
            Err(err) => {
                self.undo_entries.push_back(entry);
                Err(err)
            }
        }
    }

    /// Redoes the most recently undone operation against `storage`.
    ///
    /// If the database restoration returns an error, the entry is preserved on `redo_entries`.
    pub fn redo(&mut self, storage: &mut Storage) -> CoreResult<Option<UndoApplied>> {
        let Some(entry) = self.redo_entries.pop() else {
            return Ok(None);
        };
        match entry.apply_redo(storage) {
            Ok(focus) => {
                let label = entry.label.clone();
                self.undo_entries.push_back(entry);
                while self.undo_entries.len() > self.max_steps {
                    self.undo_entries.pop_front();
                }
                Ok(Some(UndoApplied { label, focus }))
            }
            Err(err) => {
                self.redo_entries.push(entry);
                Err(err)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Convenient Capture & Recording Helpers
// ---------------------------------------------------------------------------

/// Formats a concise Chinese operation label with quoted entity name, e.g.
/// `format_labeled_action("删除任务", "周报")` -> `"删除任务「周报」"`.
pub fn format_labeled_action(verb: &str, entity_title: &str) -> String {
    let trimmed = entity_title.trim();
    if trimmed.is_empty() {
        verb.to_string()
    } else {
        format!("{verb}「{trimmed}」")
    }
}

/// Captures a single task snapshot immediately before executing a mutation.
pub fn capture_task_before(
    storage: &Storage,
    task_id: Uuid,
) -> CoreResult<Option<TaskUndoSnapshot>> {
    storage.capture_task_snapshot(task_id)
}

/// Captures a task subtree snapshot immediately before executing a delete or subtree migration.
pub fn capture_task_subtree_before(
    storage: &Storage,
    task_id: Uuid,
) -> CoreResult<Option<TaskSubtreeSnapshot>> {
    storage.capture_task_subtree_snapshot(task_id)
}

/// Builds an [`UndoEntry`] after creating a task (capturing its persisted row + initial tags).
pub fn record_task_created(
    storage: &Storage,
    label: impl Into<String>,
    task_id: Uuid,
) -> CoreResult<Option<UndoEntry>> {
    Ok(storage
        .capture_task_subtree_snapshot(task_id)?
        .map(|created| UndoEntry::new(label, UndoOperation::CreateTask { created })))
}

/// Builds an [`UndoEntry`] for a soft-deleted task (or action group subtree) from its pre-delete
/// [`TaskSubtreeSnapshot`].
pub fn record_task_deleted(label: impl Into<String>, deleted: TaskSubtreeSnapshot) -> UndoEntry {
    UndoEntry::new(label, UndoOperation::DeleteTaskSubtree { deleted })
}

/// Builds an [`UndoEntry`] after editing a single task, capturing the post-edit snapshot from
/// `storage`.
pub fn record_task_updated(
    storage: &Storage,
    label: impl Into<String>,
    before: TaskUndoSnapshot,
) -> CoreResult<Option<UndoEntry>> {
    let task_id = before.task.id;
    Ok(storage.capture_task_snapshot(task_id)?.map(|after| {
        UndoEntry::new(
            label,
            UndoOperation::UpdateTask {
                before: Box::new(before),
                after: Box::new(after),
            },
        )
    }))
}

/// Builds an [`UndoEntry`] after editing a task subtree (e.g. moving a parent + subtasks to a new
/// project).
pub fn record_task_subtree_updated(
    storage: &Storage,
    label: impl Into<String>,
    before: TaskSubtreeSnapshot,
) -> CoreResult<Option<UndoEntry>> {
    let root_id = before.root_task_id;
    Ok(storage
        .capture_task_subtree_snapshot(root_id)?
        .map(|after| UndoEntry::new(label, UndoOperation::UpdateTaskSubtree { before, after })))
}

/// Builds an [`UndoEntry`] after calling `Storage::set_task_status_at` or
/// `Storage::skip_repeating_occurrence_at`, automatically capturing any spawned repeating
/// successor and any `F-24` auto-completed project.
pub fn record_task_completion(
    storage: &Storage,
    label: impl Into<String>,
    before_task: TaskUndoSnapshot,
    result: &TaskStatusChangeResult,
    auto_completed_project_before: Option<Project>,
) -> CoreResult<Option<UndoEntry>> {
    let Some(after_task) = storage.capture_task_snapshot(before_task.task.id)? else {
        return Ok(None);
    };
    let spawned_next_task = match &result.spawned_next_task {
        Some(view) => storage.capture_task_snapshot(view.task.id)?,
        None => None,
    };
    let auto_completed_project_after = result.auto_completed_project.clone();
    let auto_completed_project_before = if auto_completed_project_after.is_some() {
        auto_completed_project_before
    } else {
        None
    };

    Ok(Some(UndoEntry::new(
        label,
        UndoOperation::TaskCompletion {
            snapshot: Box::new(TaskCompletionUndoSnapshot {
                before_task,
                after_task,
                spawned_next_task,
                auto_completed_project_before,
                auto_completed_project_after,
            }),
        },
    )))
}

/// Builds an [`UndoEntry`] after creating a project.
pub fn record_project_created(
    storage: &Storage,
    label: impl Into<String>,
    project_id: Uuid,
) -> CoreResult<Option<UndoEntry>> {
    Ok(storage
        .capture_project_subtree_snapshot(project_id)?
        .map(|created| {
            UndoEntry::new(
                label,
                UndoOperation::CreateProject {
                    created: Box::new(created),
                },
            )
        }))
}

/// Builds an [`UndoEntry`] after editing a project.
pub fn record_project_updated(
    label: impl Into<String>,
    before: Project,
    after: Project,
) -> UndoEntry {
    UndoEntry::new(
        label,
        UndoOperation::UpdateProject {
            before: Box::new(before),
            after: Box::new(after),
        },
    )
}

/// Builds an [`UndoEntry`] after soft-deleting a project from its pre-delete subtree snapshot.
pub fn record_project_deleted(
    label: impl Into<String>,
    deleted: ProjectSubtreeSnapshot,
) -> UndoEntry {
    UndoEntry::new(
        label,
        UndoOperation::DeleteProjectSubtree {
            deleted: Box::new(deleted),
        },
    )
}

/// Builds an [`UndoEntry`] after creating a folder.
pub fn record_folder_created(
    storage: &Storage,
    label: impl Into<String>,
    folder_id: Uuid,
) -> CoreResult<Option<UndoEntry>> {
    Ok(storage
        .capture_folder_subtree_snapshot(folder_id)?
        .map(|created| UndoEntry::new(label, UndoOperation::CreateFolder { created })))
}

/// Builds an [`UndoEntry`] after editing a folder.
pub fn record_folder_updated(label: impl Into<String>, before: Folder, after: Folder) -> UndoEntry {
    UndoEntry::new(label, UndoOperation::UpdateFolder { before, after })
}

/// Builds an [`UndoEntry`] after soft-deleting a folder from its pre-delete subtree snapshot.
pub fn record_folder_deleted(
    label: impl Into<String>,
    deleted: FolderSubtreeSnapshot,
) -> UndoEntry {
    UndoEntry::new(label, UndoOperation::DeleteFolderSubtree { deleted })
}

/// Builds an [`UndoEntry`] after creating a tag.
pub fn record_tag_created(
    storage: &Storage,
    label: impl Into<String>,
    tag_id: Uuid,
) -> CoreResult<Option<UndoEntry>> {
    Ok(storage
        .capture_tag_subtree_snapshot(tag_id)?
        .map(|created| UndoEntry::new(label, UndoOperation::CreateTag { created })))
}

/// Builds an [`UndoEntry`] after editing a tag.
pub fn record_tag_updated(label: impl Into<String>, before: Tag, after: Tag) -> UndoEntry {
    UndoEntry::new(label, UndoOperation::UpdateTag { before, after })
}

/// Builds an [`UndoEntry`] after soft-deleting a tag from its pre-delete subtree snapshot.
pub fn record_tag_deleted(label: impl Into<String>, deleted: TagSubtreeSnapshot) -> UndoEntry {
    UndoEntry::new(label, UndoOperation::DeleteTagSubtree { deleted })
}

/// Builds an [`UndoEntry`] after creating a custom perspective.
pub fn record_perspective_created(
    storage: &Storage,
    label: impl Into<String>,
    perspective_id: Uuid,
) -> CoreResult<Option<UndoEntry>> {
    Ok(storage
        .capture_perspective_snapshot(perspective_id)?
        .map(|created| UndoEntry::new(label, UndoOperation::CreatePerspective { created })))
}

/// Builds an [`UndoEntry`] after editing a custom perspective.
pub fn record_perspective_updated(
    label: impl Into<String>,
    before: PerspectiveUndoSnapshot,
    after: PerspectiveUndoSnapshot,
) -> UndoEntry {
    UndoEntry::new(label, UndoOperation::UpdatePerspective { before, after })
}

/// Builds an [`UndoEntry`] after deleting a custom perspective.
pub fn record_perspective_deleted(
    label: impl Into<String>,
    deleted: PerspectiveUndoSnapshot,
) -> UndoEntry {
    UndoEntry::new(label, UndoOperation::DeletePerspective { deleted })
}

/// Builds an [`UndoEntry`] for a batch reorder / indent / outdent / cross-project drop operation.
pub fn record_sort_order_change(
    label: impl Into<String>,
    before: SortOrderSnapshot,
    after: SortOrderSnapshot,
    focus: UndoFocusHint,
) -> UndoEntry {
    UndoEntry::new(
        label,
        UndoOperation::SortOrderChange {
            before,
            after,
            focus,
        },
    )
}

/// Builds an [`UndoEntry`] for duplicating a task or action-group subtree (`OPT-18`).
pub fn record_task_duplicated(
    label: impl Into<String>,
    snapshot: DuplicateTaskUndoSnapshot,
) -> UndoEntry {
    UndoEntry::new(
        label,
        UndoOperation::DuplicateTaskSubtree {
            snapshot: Box::new(snapshot),
        },
    )
}

/// Builds an [`UndoEntry`] for duplicating a project or instantiating a template project (`OPT-18`).
pub fn record_project_duplicated(
    label: impl Into<String>,
    snapshot: DuplicateProjectUndoSnapshot,
) -> UndoEntry {
    UndoEntry::new(
        label,
        UndoOperation::DuplicateProject {
            snapshot: Box::new(snapshot),
        },
    )
}

/// Builds an [`UndoEntry`] for converting a task / action group into a project (`OPT-19`).
pub fn record_task_converted_to_project(
    label: impl Into<String>,
    snapshot: ConvertTaskToProjectUndoSnapshot,
) -> UndoEntry {
    UndoEntry::new(
        label,
        UndoOperation::ConvertTaskToProject {
            snapshot: Box::new(snapshot),
        },
    )
}

/// Builds an [`UndoEntry`] for converting a project into an action-group task (`OPT-19`).
pub fn record_project_converted_to_action_group(
    label: impl Into<String>,
    snapshot: ConvertProjectToTaskUndoSnapshot,
) -> UndoEntry {
    UndoEntry::new(
        label,
        UndoOperation::ConvertProjectToActionGroup {
            snapshot: Box::new(snapshot),
        },
    )
}

/// Formats a concise Simplified Chinese label for batch task mutations, e.g.
/// `format_batch_action("批量完成", 4)` -> `"批量完成 4 项任务"`.
pub fn format_batch_action(verb: &str, count: usize) -> String {
    let trimmed = verb.trim();
    if trimmed.is_empty() {
        format!("批量修改 {count} 项任务")
    } else {
        format!("{trimmed} {count} 项任务")
    }
}

/// Flattens nested [`UndoOperation::Batch`] operations in order into a flat vector of leaf
/// operations so multi-step batch edits remain compact and deterministic.
pub fn flatten_batch_operations(operations: Vec<UndoOperation>) -> Vec<UndoOperation> {
    let mut flat = Vec::with_capacity(operations.len());
    for op in operations {
        match op {
            UndoOperation::Batch {
                operations: nested, ..
            } => {
                flat.extend(flatten_batch_operations(nested));
            }
            leaf => flat.push(leaf),
        }
    }
    flat
}

/// Builds a single compound [`UndoEntry`] wrapping `operations` inside [`UndoOperation::Batch`],
/// flattening any nested batches in execution order.
///
/// Returns `None` if `operations` contains zero leaf operations.
pub fn record_batch(
    label: impl Into<String>,
    operations: Vec<UndoOperation>,
    focus: UndoFocusHint,
) -> Option<UndoEntry> {
    let flat = flatten_batch_operations(operations);
    if flat.is_empty() {
        return None;
    }
    Some(UndoEntry::new(
        label,
        UndoOperation::Batch {
            operations: flat,
            focus,
        },
    ))
}

/// Convenience helper combining multiple already-built [`UndoEntry`] values into a single atomic
/// [`UndoOperation::Batch`] entry so one `Ctrl+Z` reverses the entire batch in reverse order and
/// one `Ctrl+Y` replays it in forward order.
pub fn record_batch_entries(
    label: impl Into<String>,
    entries: Vec<UndoEntry>,
    focus: UndoFocusHint,
) -> Option<UndoEntry> {
    let operations = entries.into_iter().map(|entry| entry.operation).collect();
    record_batch(label, operations, focus)
}

// ---------------------------------------------------------------------------
// 4. Input Focus Anti-Hijacking & Shortcut Routing
// ---------------------------------------------------------------------------

/// Global undo/redo keyboard action matched from a [`cpui::Shortcut`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UndoShortcutAction {
    /// Undo (`Ctrl+Z` on Windows/Linux, `⌘Z` on macOS).
    Undo,
    /// Redo (`Ctrl+Y` / `Ctrl+Shift+Z` on Windows/Linux, `⇧⌘Z` / `⌘Y` on macOS).
    Redo,
}

/// Pure focus-arbitration guard determining whether global task/outline Undo/Redo shortcuts may
/// fire on the current frame.
///
/// Returns `false` whenever any `TextInput` / `Textarea` currently holds editing focus (so typing
/// inside title, note, search, quick-entry, or inline outline inputs never accidentally undoes
/// structural workspace operations) or whenever a blocking modal dialog is open.
#[inline]
pub const fn should_route_global_undo_shortcut(
    has_active_text_editor: bool,
    modal_blocks_global_undo: bool,
) -> bool {
    !has_active_text_editor && !modal_blocks_global_undo
}

/// Classifies a single [`cpui::Shortcut`] as global Undo or Redo for the given platform
/// (`is_macos == true` requires `Cmd` without `Ctrl`/`Alt`; `is_macos == false` requires `Ctrl`
/// without `Cmd`/`Alt`).
pub const fn match_undo_shortcut_for(
    shortcut: &Shortcut,
    is_macos: bool,
) -> Option<UndoShortcutAction> {
    let mods = shortcut.mods;
    if mods.alt {
        return None;
    }
    let primary_only = if is_macos {
        mods.cmd && !mods.ctrl
    } else {
        mods.ctrl && !mods.cmd
    };
    if !primary_only {
        return None;
    }
    match (shortcut.key, mods.shift) {
        (KeyCode::Char('z') | KeyCode::Char('Z'), false) => Some(UndoShortcutAction::Undo),
        (KeyCode::Char('z') | KeyCode::Char('Z'), true) => Some(UndoShortcutAction::Redo),
        (KeyCode::Char('y') | KeyCode::Char('Y'), false) => Some(UndoShortcutAction::Redo),
        _ => None,
    }
}

/// Classifies a single [`cpui::Shortcut`] as global Undo (`Ctrl+Z` / `⌘Z`) or Redo
/// (`Ctrl+Y` / `Ctrl+Shift+Z` / `⇧⌘Z`) for the current compilation target.
pub const fn match_undo_shortcut(shortcut: &Shortcut) -> Option<UndoShortcutAction> {
    match_undo_shortcut_for(shortcut, cfg!(target_os = "macos"))
}

/// Scans `shortcuts` (e.g. `ui.input().shortcuts`) for a global Undo/Redo shortcut, strictly
/// respecting [`should_route_global_undo_shortcut`].
pub fn detect_global_undo_shortcut(
    shortcuts: &[Shortcut],
    has_active_text_editor: bool,
    modal_blocks_global_undo: bool,
) -> Option<UndoShortcutAction> {
    if !should_route_global_undo_shortcut(has_active_text_editor, modal_blocks_global_undo) {
        return None;
    }
    shortcuts.iter().find_map(match_undo_shortcut)
}

// ---------------------------------------------------------------------------
// 5. Lightweight Non-Blocking Bottom Undo Toast (Zero Idle Repaint)
// ---------------------------------------------------------------------------

/// Visual/semantic variant of the bottom undo feedback toast.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UndoToastKind {
    /// Shown after an Undo completed (e.g. `"已撤销：删除任务「XXX」"`), optionally offering `[重做]`.
    Undone,
    /// Shown after a Redo completed (e.g. `"已重做：删除任务「XXX」"`), optionally offering `[撤销]`.
    Redone,
    /// Shown after a destructive or notable operation (e.g. `"已删除任务「XXX」"`), offering `[撤销]`.
    ActionRecorded,
}

impl UndoToastKind {
    const fn icon(self) -> IconName {
        match self {
            Self::Undone => IconName::Undo,
            Self::Redone => IconName::Redo,
            Self::ActionRecorded => IconName::History,
        }
    }

    const fn action_button_label(self) -> &'static str {
        match self {
            Self::Undone => "重做",
            Self::Redone | Self::ActionRecorded => "撤销",
        }
    }

    const fn action_button_aria_label(self) -> &'static str {
        match self {
            Self::Undone => "重做刚才撤销的操作",
            Self::Redone | Self::ActionRecorded => "撤销刚才的操作",
        }
    }

    const fn action_on_click(self) -> UndoToastAction {
        match self {
            Self::Undone => UndoToastAction::Redo,
            Self::Redone | Self::ActionRecorded => UndoToastAction::Undo,
        }
    }
}

/// Interactive event emitted by [`render_undo_toast`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UndoToastAction {
    /// User clicked the compact `[撤销]` action button.
    Undo,
    /// User clicked the compact `[重做]` action button.
    Redo,
    /// User clicked the `✕` close button.
    Dismiss,
}

/// Currently visible toast entry stored inside [`UndoToastState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoToastEntry {
    pub kind: UndoToastKind,
    pub message: String,
    pub show_action_button: bool,
    pub shown_at: Instant,
    pub duration: Duration,
}

/// Lightweight state holder for Fovea's bottom non-blocking undo/redo toast.
///
/// Strictly obeys the zero-idle-repaint invariant: never schedules frame-by-frame repaints while
/// visible; callers pass `now` when rendering or check [`UndoToastState::expires_at`] to arm a
/// single wake deadline if desired.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UndoToastState {
    active: Option<UndoToastEntry>,
}

impl UndoToastState {
    /// Creates an initially hidden [`UndoToastState`].
    pub const fn new() -> Self {
        Self { active: None }
    }

    /// Shows feedback after an Undo succeeded (`"已撤销：{operation_label}"`), with an optional
    /// `[重做]` button when `can_redo` is `true`.
    pub fn show_undone(&mut self, operation_label: &str, can_redo: bool, now: Instant) {
        self.show_custom(
            UndoToastKind::Undone,
            format!("已撤销：{operation_label}"),
            can_redo,
            now,
            DEFAULT_UNDO_TOAST_DURATION,
        );
    }

    /// Shows feedback after a Redo succeeded (`"已重做：{operation_label}"`), with an optional
    /// `[撤销]` button when `can_undo` is `true`.
    pub fn show_redone(&mut self, operation_label: &str, can_undo: bool, now: Instant) {
        self.show_custom(
            UndoToastKind::Redone,
            format!("已重做：{operation_label}"),
            can_undo,
            now,
            DEFAULT_UNDO_TOAST_DURATION,
        );
    }

    /// Shows feedback after a destructive or notable user action (e.g. `"已删除任务「周报」"`),
    /// offering a one-click `[撤销]` button when `can_undo` is `true`.
    pub fn show_action_recorded(
        &mut self,
        message: impl Into<String>,
        can_undo: bool,
        now: Instant,
    ) {
        self.show_custom(
            UndoToastKind::ActionRecorded,
            message,
            can_undo,
            now,
            DEFAULT_UNDO_TOAST_DURATION,
        );
    }

    /// Shows a toast with explicit kind, message, action button visibility, and display duration.
    pub fn show_custom(
        &mut self,
        kind: UndoToastKind,
        message: impl Into<String>,
        show_action_button: bool,
        now: Instant,
        duration: Duration,
    ) {
        self.active = Some(UndoToastEntry {
            kind,
            message: message.into(),
            show_action_button,
            shown_at: now,
            duration,
        });
    }

    /// Immediately hides the toast.
    pub fn dismiss(&mut self) {
        self.active = None;
    }

    /// Returns `true` if a toast entry is currently stored.
    pub fn is_visible(&self) -> bool {
        self.active.is_some()
    }

    /// Borrows the currently active toast entry, if any.
    pub fn active(&self) -> Option<&UndoToastEntry> {
        self.active.as_ref()
    }

    /// Returns the instant at which the active toast expires (useful for scheduling a single
    /// one-shot OS wake without spinning `request_repaint()`).
    pub fn expires_at(&self) -> Option<Instant> {
        self.active.as_ref().map(|e| e.shown_at + e.duration)
    }

    /// Dismisses the active toast if `now` has reached or passed `shown_at + duration`.
    /// Returns `true` if an active toast expired and was cleared.
    pub fn expire_if_elapsed(&mut self, now: Instant) -> bool {
        let expired = self
            .active
            .as_ref()
            .is_some_and(|e| now.saturating_duration_since(e.shown_at) >= e.duration);
        if expired {
            self.active = None;
        }
        expired
    }
}

/// Renders the compact bottom-centered non-blocking Undo/Redo feedback card when `state` is
/// visible and unexpired at `now`.
///
/// Automatically adapts to light and dark [`Palette`] themes, never blocks pointer interaction
/// outside the card, and **never** calls `ui.request_repaint()` while statically visible.
pub fn render_undo_toast(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut UndoToastState,
    window_w: f32,
    window_h: f32,
    now: Instant,
) -> Option<UndoToastAction> {
    state.expire_if_elapsed(now);
    let entry = state.active.clone()?;

    let card_w = (window_w - 32.0)
        .clamp(TOAST_MIN_WIDTH, TOAST_MAX_WIDTH)
        .min((window_w - 16.0).max(200.0));
    let card_x = ((window_w - card_w) / 2.0).max(8.0).round();
    let card_y = (window_h - TOAST_HEIGHT - TOAST_BOTTOM_MARGIN)
        .max(8.0)
        .round();

    let surface_bg = if palette.is_dark {
        Color::hex(0x232732)
    } else {
        palette.inspector_card_bg
    };
    let border_color = if palette.is_dark {
        Color::hex(0x3A4050)
    } else {
        palette.inspector_border
    };
    let shadow_color = Color::hex(0x000000).alpha(if palette.is_dark { 0.48 } else { 0.16 });
    let accent = palette.toolbar_active_fg;

    // Reserve deterministic horizontal space for icon, right action button, close button, padding,
    // and gaps so long task titles truncate cleanly without ever colliding with interactive buttons.
    let reserved_w = 24.0 /* px(12)*2 */
        + 16.0 /* icon */
        + 24.0 /* close btn */
        + if entry.show_action_button { 54.0 + 8.0 } else { 0.0 }
        + 24.0 /* internal gaps */;
    let avail_text_w = (card_w - reserved_w).max(60.0);
    let max_chars = ((avail_text_w / 12.5).floor() as usize).max(6);
    let display_message = truncate_toast_message(&entry.message, max_chars);

    let mut action: Option<UndoToastAction> = None;

    ui.key("fovea-undo-toast", |ui| {
        ui.overlay(Place::At(card_x, card_y))
            .w(card_w)
            .h(TOAST_HEIGHT)
            .bg(surface_bg)
            .border(1, border_color)
            .rounded(10)
            .shadow(16, 6, shadow_color)
            .px(12)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .h_fill()
                    .items_center()
                    .gap(8)
                    .children(|ui| {
                        ui.icon(entry.kind.icon()).size(15).text_color(accent);

                        ui.text(&display_message)
                            .text_size(12.5)
                            .text_color(palette.text_primary);

                        ui.spacer();

                        if entry.show_action_button
                            && toast_action_button(
                                ui,
                                palette,
                                entry.kind.action_button_label(),
                                entry.kind.action_button_aria_label(),
                            )
                        {
                            action = Some(entry.kind.action_on_click());
                        }

                        if toast_close_button(ui, palette) {
                            action = Some(UndoToastAction::Dismiss);
                        }
                    });
            });
    });

    if matches!(action, Some(UndoToastAction::Dismiss)) {
        state.dismiss();
    }

    action
}

fn toast_action_button(ui: &mut Ui<'_>, palette: &Palette, label: &str, aria_label: &str) -> bool {
    const W: f32 = 50.0;
    const H: f32 = 24.0;
    let accent = palette.toolbar_active_fg;
    let base_bg = if palette.is_dark {
        accent.alpha(0.18)
    } else {
        palette.toolbar_active_bg
    };
    let hover_bg = if palette.is_dark {
        accent.alpha(0.28)
    } else {
        palette.toolbar_active_bg.mix(accent, 0.14)
    };
    let pressed_bg = if palette.is_dark {
        accent.alpha(0.36)
    } else {
        palette.toolbar_active_bg.mix(accent, 0.24)
    };

    let resp = focusable_button_canvas(ui, W, H, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .rounded(6)
        .paint(|p| {
            let fill = if p.response().pressed() {
                pressed_bg
            } else if p.response().hovered() {
                hover_bg
            } else {
                base_bg
            };
            p.rounded(Rect::new(0.0, 0.0, W, H), 6.0, fill);
            let font = Font::ui(12.0).weight(FontWeight::MEDIUM);
            let tw = p.measure(font, label);
            let tx = ((W - tw) / 2.0).max(4.0);
            p.text(font, (tx, 4.5), label, accent);
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, aria_label);
    canvas_activated(ui, &resp, false)
}

fn toast_close_button(ui: &mut Ui<'_>, palette: &Palette) -> bool {
    const SIZE: f32 = 24.0;
    let resp = focusable_button_canvas(ui, SIZE, SIZE, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label("关闭撤销提示")
        .rounded(6)
        .paint(|p| {
            let bg = if p.response().pressed() {
                Some(palette.toolbar_pressed)
            } else if p.response().hovered() {
                Some(palette.toolbar_hover)
            } else {
                None
            };
            if let Some(fill) = bg {
                p.rounded(Rect::new(0.0, 0.0, SIZE, SIZE), 6.0, fill);
            }
            let icon_color = if p.response().hovered() {
                palette.text_primary
            } else {
                palette.text_muted
            };
            p.icon(IconName::Close, Rect::new(5.0, 5.0, 14.0, 14.0), icon_color);
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, "关闭提示");
    canvas_activated(ui, &resp, false)
}

fn truncate_toast_message(message: &str, max_chars: usize) -> String {
    let char_count = message.chars().count();
    if char_count <= max_chars {
        return message.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = message.chars().take(keep).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use chrono::NaiveDate;
    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{App, Context, Key, KeyCode, Locale, Mods, Offscreen, Shortcut, Theme, Ui};
    use fovea_core::{
        CreateProjectInput, CreateTagInput, CreateTaskInput, DuplicateProjectOptions,
        ProjectStatus, ProjectType, RepeatAnchor, RepeatRule, RepeatUnit, Storage,
        TaskLifecycleStatus, UpdateProjectInput, UpdateTaskInput, normalize_due_at,
    };

    use super::*;
    use crate::theme::{Palette, fovea_dark_theme, fovea_light_theme};

    struct ToastHarness {
        state: UndoToastState,
        window_w: f32,
        window_h: f32,
        now: Instant,
        actions: Vec<UndoToastAction>,
    }

    impl ToastHarness {
        fn new(window_w: f32, window_h: f32, now: Instant, state: UndoToastState) -> Self {
            Self {
                state,
                window_w,
                window_h,
                now,
                actions: Vec::new(),
            }
        }
    }

    impl App for ToastHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let palette = Palette::from_theme(&ui.theme());
            ui.column()
                .w(self.window_w)
                .h(self.window_h)
                .bg(palette.stage_bg)
                .children(|ui| {
                    if let Some(action) = render_undo_toast(
                        ui,
                        &palette,
                        &mut self.state,
                        self.window_w,
                        self.window_h,
                        self.now,
                    ) {
                        self.actions.push(action);
                    }
                });
        }
    }

    fn new_headless_context(theme: Theme) -> Context {
        let mut ctx = Context::new(theme);
        ctx.set_locale(Locale::zh_cn());
        ctx
    }

    fn settle_frames(ctx: &mut Context, target: &mut Offscreen, app: &mut ToastHarness) {
        ctx.input.pointer = None;
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.input.down = false;
        for _ in 0..2 {
            assert!(ctx.frame(target, app).drawn);
        }
    }

    fn find_node_bounds(ctx: &Context, role: Role, label: &str) -> Option<AccessRect> {
        let tree = ctx.accessibility();
        tree.nodes
            .iter()
            .find(|(_, node)| node.role() == role && node.label() == Some(label))
            .and_then(|(_, node)| node.bounds())
    }

    fn has_label_containing(ctx: &Context, needle: &str) -> bool {
        let tree = ctx.accessibility();
        tree.nodes.iter().any(|(_, node)| {
            node.role() == Role::Label && node.value().is_some_and(|v| v.contains(needle))
        })
    }

    fn click_node(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut ToastHarness,
        role: Role,
        label: &str,
    ) {
        let bounds = find_node_bounds(ctx, role, label)
            .unwrap_or_else(|| panic!("expected node ({role:?}, '{label}') to exist"));
        let center = (
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        ctx.input.pointer = Some(center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(target, app).drawn);
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(target, app).drawn);
        settle_frames(ctx, target, app);
    }

    #[test]
    fn undo_stack_enforces_50_step_capacity_and_evicts_oldest() {
        let mut storage = Storage::open_in_memory().unwrap();
        let mut stack = UndoStack::new();
        assert_eq!(stack.max_steps(), MAX_UNDO_STEPS);
        assert_eq!(MAX_UNDO_STEPS, 50);

        let task = storage
            .create_task(CreateTaskInput {
                title: "初始标题".to_string(),
                ..Default::default()
            })
            .unwrap();

        for step in 1..=55 {
            let before = capture_task_before(&storage, task.id).unwrap().unwrap();
            storage
                .update_task(
                    task.id,
                    UpdateTaskInput {
                        title: Some(format!("步骤 {step}")),
                        ..Default::default()
                    },
                )
                .unwrap();
            let entry = record_task_updated(&storage, format!("编辑 #{step}"), before)
                .unwrap()
                .unwrap();
            stack.push(entry);
        }

        assert_eq!(stack.undo_len(), 50);
        assert_eq!(stack.redo_len(), 0);
        assert_eq!(stack.peek_undo_label(), Some("编辑 #55"));

        // Undo all 50 retained steps -> oldest retained step (#6) reverts title to "步骤 5".
        for expected in (6..=55).rev() {
            let applied = stack.undo(&mut storage).unwrap().unwrap();
            assert_eq!(applied.label, format!("编辑 #{expected}"));
        }
        assert!(!stack.can_undo());
        assert_eq!(stack.redo_len(), 50);
        assert_eq!(storage.get_task(task.id).unwrap().unwrap().title, "步骤 5");
    }

    #[test]
    fn undo_redo_and_new_operation_clears_redo_with_database_consistency() {
        let mut storage = Storage::open_in_memory().unwrap();
        let mut stack = UndoStack::new();
        let now = NaiveDate::from_ymd_opt(2026, 12, 7)
            .unwrap()
            .and_hms_opt(11, 0, 0)
            .unwrap();

        // Step 1: Create repeating task
        let task = storage
            .create_task(CreateTaskInput {
                title: "买牛奶".to_string(),
                due_at: Some(normalize_due_at("2026-12-07 19:00").unwrap()),
                repeat_rule: Some(RepeatRule {
                    anchor: RepeatAnchor::FixedSchedule,
                    unit: RepeatUnit::Days,
                    interval: 2,
                    weekdays: Vec::new(),
                    anchor_day: None,
                    ..RepeatRule::default()
                }),
                ..Default::default()
            })
            .unwrap();
        stack.push(
            record_task_created(
                &storage,
                format_labeled_action("新建任务", &task.title),
                task.id,
            )
            .unwrap()
            .unwrap(),
        );

        // Step 2: Complete repeating task (spawns successor)
        let before_complete = capture_task_before(&storage, task.id).unwrap().unwrap();
        let status_res = storage
            .set_task_status_at(task.id, TaskLifecycleStatus::Completed, now)
            .unwrap();
        let spawned_id = status_res.spawned_next_task.as_ref().unwrap().task.id;
        stack.push(
            record_task_completion(
                &storage,
                format_labeled_action("完成任务", &task.title),
                before_complete,
                &status_res,
                None,
            )
            .unwrap()
            .unwrap(),
        );

        // Undo Step 2 -> original task active, spawned successor soft-deleted.
        let undone = stack.undo(&mut storage).unwrap().unwrap();
        assert_eq!(undone.label, "完成任务「买牛奶」");
        assert_eq!(undone.focus.task_id, Some(task.id));
        assert_eq!(
            storage
                .get_task(task.id)
                .unwrap()
                .unwrap()
                .lifecycle_status(),
            TaskLifecycleStatus::Active
        );
        assert!(storage.get_task(spawned_id).unwrap().is_none());
        assert!(stack.can_redo());

        // Redo Step 2 -> completed again & successor resurrected.
        let redone = stack.redo(&mut storage).unwrap().unwrap();
        assert_eq!(redone.label, "完成任务「买牛奶」");
        assert_eq!(
            storage
                .get_task(task.id)
                .unwrap()
                .unwrap()
                .lifecycle_status(),
            TaskLifecycleStatus::Completed
        );
        assert!(storage.get_task(spawned_id).unwrap().is_some());

        // Undo Step 2 again, then push a new edit -> redo stack MUST clear.
        let _ = stack.undo(&mut storage).unwrap().unwrap();
        assert_eq!(stack.redo_len(), 1);

        let before_edit = capture_task_before(&storage, task.id).unwrap().unwrap();
        storage
            .update_task(
                task.id,
                UpdateTaskInput {
                    title: Some("买全脂牛奶".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        stack.push(
            record_task_updated(&storage, "编辑任务「买全脂牛奶」", before_edit)
                .unwrap()
                .unwrap(),
        );
        assert!(!stack.can_redo());
        assert_eq!(stack.redo_len(), 0);
        assert_eq!(stack.undo_len(), 2);

        // Undo edit + undo create -> task soft-deleted.
        stack.undo(&mut storage).unwrap().unwrap();
        assert_eq!(storage.get_task(task.id).unwrap().unwrap().title, "买牛奶");
        stack.undo(&mut storage).unwrap().unwrap();
        assert!(storage.get_task(task.id).unwrap().is_none());
        assert_eq!(stack.undo(&mut storage).unwrap(), None);
    }

    #[test]
    fn focus_arbitration_and_undo_redo_shortcut_matching() {
        assert!(should_route_global_undo_shortcut(false, false));
        assert!(!should_route_global_undo_shortcut(true, false));
        assert!(!should_route_global_undo_shortcut(false, true));
        assert!(!should_route_global_undo_shortcut(true, true));

        let ctrl_z = Shortcut {
            mods: Mods {
                ctrl: true,
                ..Mods::default()
            },
            key: KeyCode::Char('z'),
        };
        let ctrl_shift_z = Shortcut {
            mods: Mods {
                ctrl: true,
                shift: true,
                ..Mods::default()
            },
            key: KeyCode::Char('z'),
        };
        let ctrl_y = Shortcut {
            mods: Mods {
                ctrl: true,
                ..Mods::default()
            },
            key: KeyCode::Char('y'),
        };
        let ctrl_alt_z = Shortcut {
            mods: Mods {
                ctrl: true,
                alt: true,
                ..Mods::default()
            },
            key: KeyCode::Char('z'),
        };
        let cmd_z = Shortcut {
            mods: Mods {
                cmd: true,
                ..Mods::default()
            },
            key: KeyCode::Char('z'),
        };
        let cmd_shift_z = Shortcut {
            mods: Mods {
                cmd: true,
                shift: true,
                ..Mods::default()
            },
            key: KeyCode::Char('z'),
        };

        // Windows / Linux
        assert_eq!(
            match_undo_shortcut_for(&ctrl_z, false),
            Some(UndoShortcutAction::Undo)
        );
        assert_eq!(
            match_undo_shortcut_for(&ctrl_shift_z, false),
            Some(UndoShortcutAction::Redo)
        );
        assert_eq!(
            match_undo_shortcut_for(&ctrl_y, false),
            Some(UndoShortcutAction::Redo)
        );
        assert_eq!(match_undo_shortcut_for(&ctrl_alt_z, false), None);
        assert_eq!(match_undo_shortcut_for(&cmd_z, false), None);

        // macOS
        assert_eq!(
            match_undo_shortcut_for(&cmd_z, true),
            Some(UndoShortcutAction::Undo)
        );
        assert_eq!(
            match_undo_shortcut_for(&cmd_shift_z, true),
            Some(UndoShortcutAction::Redo)
        );
        assert_eq!(match_undo_shortcut_for(&ctrl_z, true), None);

        // Platform-aware `detect_global_undo_shortcut` honors text-editor focus guard
        let platform_undo = Shortcut::command('z');
        let platform_redo = Shortcut::command('z').shift();
        assert_eq!(
            detect_global_undo_shortcut(&[platform_undo], false, false),
            Some(UndoShortcutAction::Undo)
        );
        assert_eq!(
            detect_global_undo_shortcut(&[platform_undo], true, false),
            None
        );
        assert_eq!(
            detect_global_undo_shortcut(&[platform_redo], false, true),
            None
        );
        assert_eq!(
            detect_global_undo_shortcut(&[platform_redo], false, false),
            Some(UndoShortcutAction::Redo)
        );
    }

    #[test]
    fn offscreen_undo_toast_renders_light_and_dark_and_handles_clicks() {
        let base_now = Instant::now();
        for theme in [fovea_light_theme(), fovea_dark_theme()] {
            let mut ctx = new_headless_context(theme);
            let mut target = Offscreen::new(840.0, 560.0, 1.5).expect("150% DPI offscreen init");

            // 1. Undone toast with [重做] button
            let mut state = UndoToastState::new();
            state.show_undone("删除任务「Q4 周报」", true, base_now);
            let mut app = ToastHarness::new(840.0, 560.0, base_now, state);
            settle_frames(&mut ctx, &mut target, &mut app);

            assert!(has_label_containing(&ctx, "已撤销：删除任务「Q4 周报」"));
            click_node(
                &mut ctx,
                &mut target,
                &mut app,
                Role::Button,
                "重做刚才撤销的操作",
            );
            assert_eq!(app.actions.last(), Some(&UndoToastAction::Redo));

            // 2. ActionRecorded toast with [撤销] button
            app.state
                .show_action_recorded("已删除任务「整理发票」", true, base_now);
            settle_frames(&mut ctx, &mut target, &mut app);
            assert!(has_label_containing(&ctx, "已删除任务「整理发票」"));
            click_node(
                &mut ctx,
                &mut target,
                &mut app,
                Role::Button,
                "撤销刚才的操作",
            );
            assert_eq!(app.actions.last(), Some(&UndoToastAction::Undo));

            // 3. Close button `✕` dismisses the toast
            click_node(
                &mut ctx,
                &mut target,
                &mut app,
                Role::Button,
                "关闭撤销提示",
            );
            assert_eq!(app.actions.last(), Some(&UndoToastAction::Dismiss));
            assert!(!app.state.is_visible());
            assert!(find_node_bounds(&ctx, Role::Button, "关闭撤销提示").is_none());
        }
    }

    #[test]
    fn offscreen_undo_toast_maintains_zero_idle_repaint_for_30_frames_and_expires_lazily() {
        let base_now = Instant::now();
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(900.0, 600.0, 1.0).expect("offscreen init");

        let mut state = UndoToastState::new();
        state.show_undone("完成任务「提交 PR」", true, base_now);
        assert_eq!(
            state.expires_at(),
            Some(base_now + DEFAULT_UNDO_TOAST_DURATION)
        );
        let mut app = ToastHarness::new(900.0, 600.0, base_now, state);
        settle_frames(&mut ctx, &mut target, &mut app);

        // 30 consecutive steady-state idle frames while toast is visible MUST all have repaint == false.
        for frame_idx in 0..30 {
            let out = ctx.frame(&mut target, &mut app);
            assert!(
                !out.repaint,
                "frame #{frame_idx}: static visible undo toast must NEVER request repaint"
            );
        }
        assert!(app.state.is_visible());

        // Advancing `now` past the 3.5s threshold naturally clears the toast on the next pass.
        app.now = base_now + DEFAULT_UNDO_TOAST_DURATION + Duration::from_millis(50);
        let expired_out = ctx.frame(&mut target, &mut app);
        assert!(!app.state.is_visible());
        assert!(!expired_out.repaint);
        assert!(find_node_bounds(&ctx, Role::Button, "关闭撤销提示").is_none());
    }

    #[test]
    fn offscreen_undo_toast_narrow_window_has_no_overflow_or_overlap() {
        let base_now = Instant::now();
        let mut ctx = new_headless_context(fovea_dark_theme());
        let mut target = Offscreen::new(360.0, 480.0, 1.5).expect("narrow offscreen init");

        let mut state = UndoToastState::new();
        state.show_undone(
            "移动任务「这是一个特别特别长的测试任务标题用于验证窄窗口截断不溢出」到「核心重构项目」",
            true,
            base_now,
        );
        let mut app = ToastHarness::new(360.0, 480.0, base_now, state);
        settle_frames(&mut ctx, &mut target, &mut app);

        let redo_bounds = find_node_bounds(&ctx, Role::Button, "重做刚才撤销的操作")
            .expect("redo button should be present");
        let close_bounds = find_node_bounds(&ctx, Role::Button, "关闭撤销提示")
            .expect("close button should be present");

        assert!(redo_bounds.x0 >= 0.0 && redo_bounds.x1 <= 360.5);
        assert!(close_bounds.x0 >= 0.0 && close_bounds.x1 <= 360.5);
        assert!(
            redo_bounds.x1 <= close_bounds.x0 + 0.5,
            "redo button ({redo_bounds:?}) must not overlap close button ({close_bounds:?})"
        );
        let _ = Key::Escape;
    }

    #[test]
    fn undo_stack_covers_project_folder_tag_perspective_sort_order_and_batch_roundtrips() {
        use fovea_core::{
            CreateFolderInput, CreatePerspectiveInput, CreateProjectInput, CreateTagInput,
            SortOrder, UpdateFolderInput, UpdateProjectInput, UpdateTagInput,
        };

        let mut storage = Storage::open_in_memory().unwrap();
        let mut stack = UndoStack::new();

        // Folder create + rename + delete
        let folder = storage
            .create_folder(CreateFolderInput {
                title: "项目集".to_string(),
                ..Default::default()
            })
            .unwrap();
        stack.push(
            record_folder_created(&storage, "新建文件夹「项目集」", folder.id)
                .unwrap()
                .unwrap(),
        );
        let renamed_folder = storage
            .update_folder(
                folder.id,
                UpdateFolderInput {
                    title: Some("工作项目集".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        stack.push(record_folder_updated(
            "重命名文件夹「工作项目集」",
            folder.clone(),
            renamed_folder.clone(),
        ));

        // Project create + update + delete subtree
        let project = storage
            .create_project(CreateProjectInput {
                title: "桌面体验优化".to_string(),
                folder_id: Some(folder.id),
                ..Default::default()
            })
            .unwrap();
        stack.push(
            record_project_created(&storage, "新建项目「桌面体验优化」", project.id)
                .unwrap()
                .unwrap(),
        );
        let updated_project = storage
            .update_project(
                project.id,
                UpdateProjectInput {
                    flagged: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
        stack.push(record_project_updated(
            "标注项目「桌面体验优化」",
            project.clone(),
            updated_project,
        ));

        // Tag create + update
        let tag = storage
            .create_tag(CreateTagInput {
                title: "安全网".to_string(),
                ..Default::default()
            })
            .unwrap();
        stack.push(
            record_tag_created(&storage, "新建标签「安全网」", tag.id)
                .unwrap()
                .unwrap(),
        );
        let updated_tag = storage
            .update_tag(
                tag.id,
                UpdateTagInput {
                    title: Some("核心安全网".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        stack.push(record_tag_updated("重命名标签", tag.clone(), updated_tag));

        // Perspective create + delete
        let persp = storage
            .create_perspective(CreatePerspectiveInput {
                title: "聚焦".to_string(),
                filter_rules_json: r#"{"version":1,"rule":{"kind":"all","rules":[]}}"#.to_string(),
                sort_order: SortOrder::Asc,
                ..Default::default()
            })
            .unwrap();
        stack.push(
            record_perspective_created(&storage, "新建透视「聚焦」", persp.id)
                .unwrap()
                .unwrap(),
        );
        let persp_snap = storage
            .capture_perspective_snapshot(persp.id)
            .unwrap()
            .unwrap();
        storage.soft_delete_perspective(persp.id).unwrap();
        stack.push(record_perspective_deleted("删除透视「聚焦」", persp_snap));

        // Tasks + SortOrderChange
        let t1 = storage
            .create_task(CreateTaskInput {
                title: "步骤一".to_string(),
                project_id: Some(project.id),
                ..Default::default()
            })
            .unwrap();
        let t2 = storage
            .create_task(CreateTaskInput {
                title: "步骤二".to_string(),
                project_id: Some(project.id),
                ..Default::default()
            })
            .unwrap();
        let before_order = storage
            .capture_task_container_order_snapshot(Some(project.id))
            .unwrap();
        storage.reorder_task(t2.id, None, Some(t1.id)).unwrap();
        let after_order = storage
            .capture_task_container_order_snapshot(Some(project.id))
            .unwrap();
        stack.push(record_sort_order_change(
            "调整任务顺序",
            before_order,
            after_order,
            UndoFocusHint::task(t2.id, Some(project.id)),
        ));

        // Undo SortOrderChange -> [t1, t2]
        let undone_order = stack.undo(&mut storage).unwrap().unwrap();
        assert_eq!(undone_order.focus.task_id, Some(t2.id));
        let ids: Vec<Uuid> = storage
            .list_project_tasks(project.id, false)
            .unwrap()
            .into_iter()
            .map(|v| v.task.id)
            .collect();
        assert_eq!(ids, vec![t1.id, t2.id]);

        // Redo SortOrderChange -> [t2, t1]
        stack.redo(&mut storage).unwrap().unwrap();
        let ids_after_redo: Vec<Uuid> = storage
            .list_project_tasks(project.id, false)
            .unwrap()
            .into_iter()
            .map(|v| v.task.id)
            .collect();
        assert_eq!(ids_after_redo, vec![t2.id, t1.id]);

        // Unwind entire stack cleanly, then redo entire stack cleanly!
        let total_steps = stack.undo_len();
        for _ in 0..total_steps {
            assert!(stack.undo(&mut storage).unwrap().is_some());
        }
        assert!(storage.get_folder(folder.id).unwrap().is_none());
        assert!(storage.get_project(project.id).unwrap().is_none());
        assert!(storage.get_tag(tag.id).unwrap().is_none());
        assert!(storage.get_perspective(persp.id).unwrap().is_none());

        for _ in 0..total_steps {
            assert!(stack.redo(&mut storage).unwrap().is_some());
        }
        assert_eq!(
            storage.get_folder(folder.id).unwrap().unwrap().title,
            "工作项目集"
        );
        assert!(storage.get_project(project.id).unwrap().unwrap().flagged);
        assert_eq!(
            storage.get_tag(tag.id).unwrap().unwrap().title,
            "核心安全网"
        );
        assert!(storage.get_perspective(persp.id).unwrap().is_none());
    }

    #[test]
    fn batch_undo_and_redo_reverses_mixed_multi_task_mutations_atomically() {
        use fovea_core::{CreateProjectInput, CreateTagInput, normalize_defer_at};

        let mut storage = Storage::open_in_memory().unwrap();
        let mut stack = UndoStack::new();
        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();

        let project = storage
            .create_project(CreateProjectInput {
                title: "季度发布".to_string(),
                ..Default::default()
            })
            .unwrap();
        let tag_a = storage
            .create_tag(CreateTagInput {
                title: "高优".to_string(),
                ..Default::default()
            })
            .unwrap();
        let tag_b = storage
            .create_tag(CreateTagInput {
                title: "待评审".to_string(),
                ..Default::default()
            })
            .unwrap();

        // Task 1: regular inbox task -> will be moved to project, tagged, flagged, scheduled.
        let t1 = storage
            .create_task(CreateTaskInput {
                title: "整理发布清单".to_string(),
                ..Default::default()
            })
            .unwrap();

        // Task 2: repeating task -> will be completed in the same batch (spawning successor).
        let t2 = storage
            .create_task(CreateTaskInput {
                title: "每日构建巡检".to_string(),
                due_at: Some(normalize_due_at("2026-12-08 18:00").unwrap()),
                repeat_rule: Some(RepeatRule {
                    anchor: RepeatAnchor::FixedSchedule,
                    unit: RepeatUnit::Days,
                    interval: 1,
                    weekdays: Vec::new(),
                    anchor_day: None,
                    ..RepeatRule::default()
                }),
                ..Default::default()
            })
            .unwrap();

        // Task 3 + Child 3a: action group subtree -> will be soft-deleted in the same batch.
        let t3_parent = storage
            .create_task(CreateTaskInput {
                title: "清理旧环境".to_string(),
                ..Default::default()
            })
            .unwrap();
        let t3_child = storage
            .create_task(CreateTaskInput {
                title: "删除过期快照".to_string(),
                parent_task_id: Some(t3_parent.id),
                ..Default::default()
            })
            .unwrap();
        storage.set_task_tags(t3_child.id, &[tag_a.id]).unwrap();

        // Execute all three heterogeneous mutations and wrap them in ONE UndoOperation::Batch.
        let mut batch_entries = Vec::new();

        // 1) Update t1 project + defer + due + flag + tags
        let before_t1 = capture_task_before(&storage, t1.id).unwrap().unwrap();
        storage
            .update_task(
                t1.id,
                UpdateTaskInput {
                    project_id: Some(Some(project.id)),
                    defer_at: Some(Some(normalize_defer_at("2026-12-09 09:00").unwrap())),
                    due_at: Some(Some(normalize_due_at("2026-12-12 23:59").unwrap())),
                    flagged: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
        storage.set_task_tags(t1.id, &[tag_a.id, tag_b.id]).unwrap();
        batch_entries.push(
            record_task_updated(&storage, "批量更新任务", before_t1)
                .unwrap()
                .unwrap(),
        );

        // 2) Complete repeating task t2 (spawns successor)
        let before_t2 = capture_task_before(&storage, t2.id).unwrap().unwrap();
        let complete_res = storage
            .set_task_status_at(t2.id, TaskLifecycleStatus::Completed, now)
            .unwrap();
        let spawned_t2_id = complete_res.spawned_next_task.as_ref().unwrap().task.id;
        batch_entries.push(
            record_task_completion(&storage, "批量完成任务", before_t2, &complete_res, None)
                .unwrap()
                .unwrap(),
        );

        // 3) Soft-delete action group subtree (t3_parent + t3_child)
        let deleted_t3 = capture_task_subtree_before(&storage, t3_parent.id)
            .unwrap()
            .unwrap();
        storage.soft_delete_task(t3_parent.id).unwrap();
        batch_entries.push(record_task_deleted("批量删除任务", deleted_t3));

        let batch_entry = record_batch_entries(
            format_batch_action("批量操作", 3),
            batch_entries,
            UndoFocusHint::task(t1.id, Some(project.id)),
        )
        .expect("non-empty batch entry");
        assert_eq!(batch_entry.operation.operation_count(), 3);
        stack.push(batch_entry);
        assert_eq!(stack.undo_len(), 1);

        // Verify post-mutation state before Undo.
        let active_tag_ids = |storage: &Storage, id: Uuid| -> Vec<Uuid> {
            storage.capture_task_snapshot(id).unwrap().unwrap().tag_ids
        };
        assert_eq!(
            storage.get_task(t1.id).unwrap().unwrap().project_id,
            Some(project.id)
        );
        assert!(storage.get_task(t1.id).unwrap().unwrap().flagged);
        assert_eq!(active_tag_ids(&storage, t1.id), vec![tag_a.id, tag_b.id]);
        assert_eq!(
            storage.get_task(t2.id).unwrap().unwrap().lifecycle_status(),
            TaskLifecycleStatus::Completed
        );
        assert!(storage.get_task(spawned_t2_id).unwrap().is_some());
        assert!(storage.get_task(t3_parent.id).unwrap().is_none());
        assert!(storage.get_task(t3_child.id).unwrap().is_none());

        // Single Ctrl+Z undoes ALL 3 mutations cleanly in reverse order!
        let undone = stack.undo(&mut storage).unwrap().unwrap();
        assert_eq!(undone.label, "批量操作 3 项任务");
        assert_eq!(undone.focus, UndoFocusHint::task(t1.id, Some(project.id)));

        let t1_after_undo = storage.get_task(t1.id).unwrap().unwrap();
        assert_eq!(t1_after_undo.project_id, None);
        assert_eq!(t1_after_undo.defer_at, None);
        assert_eq!(t1_after_undo.due_at, None);
        assert!(!t1_after_undo.flagged);
        assert!(active_tag_ids(&storage, t1.id).is_empty());

        let t2_after_undo = storage.get_task(t2.id).unwrap().unwrap();
        assert_eq!(
            t2_after_undo.lifecycle_status(),
            TaskLifecycleStatus::Active
        );
        assert!(storage.get_task(spawned_t2_id).unwrap().is_none());

        let t3_parent_resurrected = storage.get_task(t3_parent.id).unwrap().unwrap();
        let t3_child_resurrected = storage.get_task(t3_child.id).unwrap().unwrap();
        assert_eq!(t3_parent_resurrected.title, "清理旧环境");
        assert_eq!(t3_child_resurrected.parent_task_id, Some(t3_parent.id));
        assert_eq!(active_tag_ids(&storage, t3_child.id), vec![tag_a.id]);

        // Single Ctrl+Y reapplies ALL 3 mutations in forward order!
        let redone = stack.redo(&mut storage).unwrap().unwrap();
        assert_eq!(redone.label, "批量操作 3 项任务");
        assert_eq!(
            storage.get_task(t1.id).unwrap().unwrap().project_id,
            Some(project.id)
        );
        assert!(storage.get_task(t1.id).unwrap().unwrap().flagged);
        assert_eq!(active_tag_ids(&storage, t1.id), vec![tag_a.id, tag_b.id]);
        assert_eq!(
            storage.get_task(t2.id).unwrap().unwrap().lifecycle_status(),
            TaskLifecycleStatus::Completed
        );
        assert!(storage.get_task(spawned_t2_id).unwrap().is_some());
        assert!(storage.get_task(t3_parent.id).unwrap().is_none());
        assert!(storage.get_task(t3_child.id).unwrap().is_none());
    }

    #[test]
    fn batch_undo_executes_reverse_order_and_redo_executes_forward_order() {
        use fovea_core::CreateTagInput;

        let mut storage = Storage::open_in_memory().unwrap();
        let mut stack = UndoStack::new();

        let tag = storage
            .create_tag(CreateTagInput {
                title: "顺序验证".to_string(),
                ..Default::default()
            })
            .unwrap();
        let task = storage
            .create_task(CreateTaskInput {
                title: "阶段 A".to_string(),
                ..Default::default()
            })
            .unwrap();

        // Two sequential mutations to the SAME task inside one Batch:
        // Op 1: "阶段 A" -> "阶段 B" + attach tag
        // Op 2: "阶段 B" -> "阶段 C" + flagged = true
        // If Undo ran forward (Op 1 then Op 2), title would end up at "阶段 B" (WRONG!).
        // Reverse Undo (Op 2 then Op 1) restores "阶段 A", unflagged, zero tags.
        // Forward Redo (Op 1 then Op 2) restores "阶段 C", flagged, with tag.
        let before_1 = capture_task_before(&storage, task.id).unwrap().unwrap();
        storage
            .update_task(
                task.id,
                UpdateTaskInput {
                    title: Some("阶段 B".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        storage.set_task_tags(task.id, &[tag.id]).unwrap();
        let op1 = record_task_updated(&storage, "步 1", before_1)
            .unwrap()
            .unwrap();

        let before_2 = capture_task_before(&storage, task.id).unwrap().unwrap();
        storage
            .update_task(
                task.id,
                UpdateTaskInput {
                    title: Some("阶段 C".to_string()),
                    flagged: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
        let op2 = record_task_updated(&storage, "步 2", before_2)
            .unwrap()
            .unwrap();

        let batch = record_batch_entries("两步组合变更", vec![op1, op2], UndoFocusHint::default())
            .expect("batch created");
        stack.push(batch);

        // Undo in reverse: must reach "阶段 A", unflagged, 0 tags, with fallback focus on task.id.
        let undone = stack.undo(&mut storage).unwrap().unwrap();
        assert_eq!(undone.focus.task_id, Some(task.id));
        let reverted = storage.get_task(task.id).unwrap().unwrap();
        assert_eq!(reverted.title, "阶段 A");
        assert!(!reverted.flagged);
        assert!(
            storage
                .capture_task_snapshot(task.id)
                .unwrap()
                .unwrap()
                .tag_ids
                .is_empty()
        );

        // Redo in forward order: must reach "阶段 C", flagged, 1 tag.
        let redone = stack.redo(&mut storage).unwrap().unwrap();
        assert_eq!(redone.focus.task_id, Some(task.id));
        let reapplied = storage.get_task(task.id).unwrap().unwrap();
        assert_eq!(reapplied.title, "阶段 C");
        assert!(reapplied.flagged);
        assert_eq!(
            storage
                .capture_task_snapshot(task.id)
                .unwrap()
                .unwrap()
                .tag_ids,
            vec![tag.id]
        );
    }

    #[test]
    fn record_batch_flattens_nested_batches_and_handles_empty_inputs() {
        let mut storage = Storage::open_in_memory().unwrap();
        assert!(record_batch("空批量", Vec::new(), UndoFocusHint::default()).is_none());
        assert!(record_batch_entries("空批量", Vec::new(), UndoFocusHint::default()).is_none());
        assert_eq!(format_batch_action("批量标旗", 5), "批量标旗 5 项任务");
        assert_eq!(format_batch_action("   ", 2), "批量修改 2 项任务");

        let t1 = storage
            .create_task(CreateTaskInput {
                title: "任务一".to_string(),
                ..Default::default()
            })
            .unwrap();
        let t2 = storage
            .create_task(CreateTaskInput {
                title: "任务二".to_string(),
                ..Default::default()
            })
            .unwrap();

        let e1 = record_task_created(&storage, "创建1", t1.id)
            .unwrap()
            .unwrap();
        let e2 = record_task_created(&storage, "创建2", t2.id)
            .unwrap()
            .unwrap();

        let inner = record_batch("内层", vec![e1.operation], UndoFocusHint::default()).unwrap();
        let outer = record_batch(
            "外层组合",
            vec![inner.operation, e2.operation],
            UndoFocusHint::task(t2.id, None),
        )
        .unwrap();

        assert_eq!(outer.operation.operation_count(), 2);
        match &outer.operation {
            UndoOperation::Batch { operations, focus } => {
                assert_eq!(operations.len(), 2);
                assert!(matches!(operations[0], UndoOperation::CreateTask { .. }));
                assert!(matches!(operations[1], UndoOperation::CreateTask { .. }));
                assert_eq!(focus.task_id, Some(t2.id));
            }
            other => panic!("expected flattened Batch, got {other:?}"),
        }
    }

    #[test]
    fn undo_stack_duplicate_task_subtree_undo_redo_and_focus_hint() {
        let mut storage = Storage::open_in_memory().unwrap();
        let mut stack = UndoStack::new();

        let tag = storage
            .create_tag(CreateTagInput {
                title: "清单".to_string(),
                ..Default::default()
            })
            .unwrap();
        let root = storage
            .create_task(CreateTaskInput {
                title: "出差准备".to_string(),
                planned_at: Some(
                    fovea_core::FloatingLocalDateTime::parse_datetime("2026-12-14T09:00").unwrap(),
                ),
                tag_ids: vec![tag.id],
                ..Default::default()
            })
            .unwrap();
        let child = storage
            .create_task(CreateTaskInput {
                title: "订机票".to_string(),
                parent_task_id: Some(root.id),
                ..Default::default()
            })
            .unwrap();
        let grand = storage
            .create_task(CreateTaskInput {
                title: "选靠窗座位".to_string(),
                parent_task_id: Some(child.id),
                tag_ids: vec![tag.id],
                ..Default::default()
            })
            .unwrap();

        let dup = storage.duplicate_task_subtree(root.id).unwrap();
        let dup_root_id = dup.root_task.id;
        let dup_ids: Vec<Uuid> = dup.duplicated_tasks.iter().map(|t| t.id).collect();
        assert_eq!(dup_ids.len(), 3);
        assert!(
            dup_ids
                .iter()
                .all(|id| *id != root.id && *id != child.id && *id != grand.id)
        );

        stack.push(record_task_duplicated(
            format_labeled_action("复制副本", &dup.root_task.title),
            dup.undo_snapshot,
        ));

        let undone = stack.undo(&mut storage).unwrap().unwrap();
        assert_eq!(undone.focus.task_id, Some(root.id));
        for id in &dup_ids {
            assert!(storage.get_task(*id).unwrap().is_none());
        }
        assert!(storage.get_task(root.id).unwrap().is_some());

        let redone = stack.redo(&mut storage).unwrap().unwrap();
        assert_eq!(redone.focus.task_id, Some(dup_root_id));
        for id in &dup_ids {
            assert!(storage.get_task(*id).unwrap().is_some());
        }
    }

    #[test]
    fn undo_stack_duplicate_on_hold_template_project_undo_redo() {
        let mut storage = Storage::open_in_memory().unwrap();
        let mut stack = UndoStack::new();

        let template = storage
            .create_project(CreateProjectInput {
                title: "上线模板".to_string(),
                ..Default::default()
            })
            .unwrap();
        storage
            .update_project(
                template.id,
                UpdateProjectInput {
                    status: Some(ProjectStatus::OnHold),
                    ..Default::default()
                },
            )
            .unwrap();
        let step = storage
            .create_task(CreateTaskInput {
                title: "灰度验收".to_string(),
                project_id: Some(template.id),
                ..Default::default()
            })
            .unwrap();
        storage
            .set_task_status(step.id, TaskLifecycleStatus::Completed)
            .unwrap();

        let dup = storage
            .duplicate_project(
                template.id,
                DuplicateProjectOptions::from_template(Some("12月版本上线".to_string())),
            )
            .unwrap();
        let new_proj_id = dup.project.id;
        let new_step_id = dup.duplicated_tasks[0].id;
        assert_eq!(dup.project.status, ProjectStatus::Active);
        assert_eq!(
            dup.duplicated_tasks[0].lifecycle_status(),
            TaskLifecycleStatus::Active
        );

        stack.push(record_project_duplicated(
            format_labeled_action("从模板创建项目", &dup.project.title),
            dup.undo_snapshot,
        ));

        let undone = stack.undo(&mut storage).unwrap().unwrap();
        assert_eq!(undone.focus.project_id, Some(template.id));
        assert!(storage.get_project(new_proj_id).unwrap().is_none());
        assert!(storage.get_task(new_step_id).unwrap().is_none());

        let redone = stack.redo(&mut storage).unwrap().unwrap();
        assert_eq!(redone.focus.project_id, Some(new_proj_id));
        assert_eq!(
            storage.get_project(new_proj_id).unwrap().unwrap().status,
            ProjectStatus::Active
        );
        assert_eq!(
            storage
                .get_task(new_step_id)
                .unwrap()
                .unwrap()
                .lifecycle_status(),
            TaskLifecycleStatus::Active
        );
    }

    #[test]
    fn undo_stack_convert_task_to_project_undo_redo_and_focus() {
        let mut storage = Storage::open_in_memory().unwrap();
        let mut stack = UndoStack::new();

        let tag = storage
            .create_tag(CreateTagInput {
                title: "收件箱标签".to_string(),
                ..Default::default()
            })
            .unwrap();
        let action_group = storage
            .create_task(CreateTaskInput {
                title: "筹备技术分享".to_string(),
                order_mode: fovea_core::OrderMode::Sequential,
                tag_ids: vec![tag.id],
                ..Default::default()
            })
            .unwrap();
        let sub = storage
            .create_task(CreateTaskInput {
                title: "制作幻灯片".to_string(),
                parent_task_id: Some(action_group.id),
                ..Default::default()
            })
            .unwrap();

        let out = storage
            .convert_task_to_project(action_group.id, None)
            .unwrap();
        let proj_id = out.project.id;
        stack.push(record_task_converted_to_project(
            format_labeled_action("转换为项目", &out.project.title),
            out.undo_snapshot,
        ));

        let undone = stack.undo(&mut storage).unwrap().unwrap();
        assert_eq!(undone.focus.task_id, Some(action_group.id));
        assert!(storage.get_project(proj_id).unwrap().is_none());
        assert!(storage.get_task(action_group.id).unwrap().is_some());
        assert_eq!(
            storage
                .capture_task_snapshot(action_group.id)
                .unwrap()
                .unwrap()
                .tag_ids,
            vec![tag.id]
        );
        assert_eq!(
            storage.get_task(sub.id).unwrap().unwrap().parent_task_id,
            Some(action_group.id)
        );

        let redone = stack.redo(&mut storage).unwrap().unwrap();
        assert_eq!(redone.focus.project_id, Some(proj_id));
        assert!(storage.get_project(proj_id).unwrap().is_some());
        assert!(storage.get_task(action_group.id).unwrap().is_none());
        assert_eq!(
            storage.get_task(sub.id).unwrap().unwrap().project_id,
            Some(proj_id)
        );
        assert_eq!(
            storage.get_task(sub.id).unwrap().unwrap().parent_task_id,
            None
        );
    }

    #[test]
    fn undo_stack_convert_project_to_action_group_undo_redo_and_focus() {
        let mut storage = Storage::open_in_memory().unwrap();
        let mut stack = UndoStack::new();

        let target = storage
            .create_project(CreateProjectInput {
                title: "总目标".to_string(),
                ..Default::default()
            })
            .unwrap();
        let src = storage
            .create_project(CreateProjectInput {
                title: "子阶段".to_string(),
                project_type: ProjectType::Sequential,
                ..Default::default()
            })
            .unwrap();
        let step = storage
            .create_task(CreateTaskInput {
                title: "阶段任务".to_string(),
                project_id: Some(src.id),
                ..Default::default()
            })
            .unwrap();

        let out = storage
            .convert_project_to_action_group(src.id, Some(target.id))
            .unwrap();
        let group_id = out.action_group_task.id;
        stack.push(record_project_converted_to_action_group(
            format_labeled_action("转为行动组", &out.action_group_task.title),
            out.undo_snapshot,
        ));

        let undone = stack.undo(&mut storage).unwrap().unwrap();
        assert_eq!(undone.focus.project_id, Some(src.id));
        assert!(storage.get_project(src.id).unwrap().is_some());
        assert!(storage.get_task(group_id).unwrap().is_none());
        let step_undone = storage.get_task(step.id).unwrap().unwrap();
        assert_eq!(step_undone.project_id, Some(src.id));
        assert_eq!(step_undone.parent_task_id, None);

        let redone = stack.redo(&mut storage).unwrap().unwrap();
        assert_eq!(redone.focus.task_id, Some(group_id));
        assert_eq!(redone.focus.project_id, Some(target.id));
        assert!(storage.get_project(src.id).unwrap().is_none());
        let step_redone = storage.get_task(step.id).unwrap().unwrap();
        assert_eq!(step_redone.project_id, Some(target.id));
        assert_eq!(step_redone.parent_task_id, Some(group_id));
    }
}
