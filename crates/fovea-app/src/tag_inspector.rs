//! OmniFocus 4-inspired right-hand Tag Inspector panel and Mutually Exclusive Tag Group
//! visual helpers (`OPT-20`).
//!
//! Renders strictly from cached in-memory [`TagSummary`] slices with zero SQLite I/O during
//! frame rendering, adapting cleanly to both Light and Dark [`Palette`] themes and 150% DPI
//! scaling while maintaining zero steady-state repaints (`repaint == false`).
//!
//! Every user interaction emits a typed [`TagInspectorAction`] for the host shell (`FoveaApp`)
//! to persist transactionally and record on the Undo stack.

use std::collections::{HashMap, HashSet};

use cpui::accesskit::Role;
use cpui::{Color, CursorIcon, Font, FontWeight, IconName, Key, KeyCode, Rect, Sizing, Style, Ui};
use fovea_core::storage::tags::exclusive_sibling_group_parent;
use fovea_core::{MAX_HIERARCHY_DEPTH, Tag, TagStatus, TagSummary};
use uuid::Uuid;

use crate::outline::{flatten_tag_outline, tag_ancestor_breadcrumb_path};
use crate::theme::{COLOR_TAGS, Palette, tag_status_label};
use crate::widgets::{canvas_activated, focusable_button_canvas};

const COLOR_TRANSPARENT: Color = Color::hex(0x000000).alpha(0.0);
const COLOR_WHITE: Color = Color::hex(0xFFFFFF);

/// Helper explanation displayed under the mutually-exclusive switch capsule (`OPT-20`).
pub const EXCLUSIVE_CHILDREN_HELP_TEXT: &str =
    "开启后，同一任务在此标签的直接子标签中最多只能同时持有一项（适合精力高/中/低、看板状态等）";

// ---------------------------------------------------------------------------
// 1. Public State, Context, and Action Types
// ---------------------------------------------------------------------------

/// Deferred CRUD or navigation action emitted by [`render_tag_inspector_panel`] during a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagInspectorAction {
    /// Commit a trimmed, non-empty tag title update.
    UpdateTitle { tag_id: Uuid, title: String },
    /// Reverted an empty or whitespace-only title draft back to the persisted baseline.
    RevertEmptyTitle { tag_id: Uuid },
    /// Switch tag availability status between [`TagStatus::Active`] and [`TagStatus::OnHold`].
    SetStatus { tag_id: Uuid, status: TagStatus },
    /// Move tag to root (`None`) or under another acyclic parent tag (`Some(id)`).
    SetParentTag {
        tag_id: Uuid,
        parent_tag_id: Option<Uuid>,
    },
    /// Toggle `children_mutually_exclusive` on this tag (`OPT-20`).
    SetChildrenMutuallyExclusive {
        tag_id: Uuid,
        mutually_exclusive: bool,
    },
    /// Create a new direct child tag beneath `parent_tag_id`.
    CreateChildTag { parent_tag_id: Uuid },
    /// Create a new task / action pre-attached with `tag_id`.
    CreateTaskWithTag { tag_id: Uuid },
    /// Delete (soft-delete) `tag_id`.
    DeleteTag { tag_id: Uuid },
    /// Navigate/focus a direct child tag when clicked from the child preview pills.
    SelectTag { tag_id: Uuid },
}

/// In-memory draft & focus state owned by the host shell for the right-hand Tag Inspector.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TagInspectorState {
    /// Currently synchronized tag ID (`None` before first sync).
    pub tag_id: Option<Uuid>,
    /// Live editable title draft buffer bound to the top title `TextInput`.
    pub title_draft: String,
    /// Last persisted SQLite baseline title for `tag_id`.
    pub last_synced_title: String,
    /// Whether the title `TextInput` held keyboard focus on the previous pass.
    pub title_was_focused: bool,
    /// One-shot focus request (e.g. triggered by context menu「在检查器中编辑」or `F2`).
    pub focus_title_requested: bool,
    /// Monotonic sub-key epoch bumped on `Escape` so CPUI cleanly drops focus and resets
    /// internal caret/selection state for the reverted title input.
    title_input_epoch: u64,
}

impl TagInspectorState {
    /// Synchronizes draft buffers with `tag` without clobbering actively edited text.
    pub fn sync_from(&mut self, tag: &Tag) {
        if self.tag_id != Some(tag.id) {
            self.tag_id = Some(tag.id);
            self.title_draft = tag.title.clone();
            self.last_synced_title = tag.title.clone();
            self.title_was_focused = false;
            return;
        }

        if !self.title_was_focused
            && self.title_draft == self.last_synced_title
            && self.last_synced_title != tag.title
        {
            self.title_draft = tag.title.clone();
            self.last_synced_title = tag.title.clone();
        }
    }

    /// Requests keyboard focus on the tag title input on the next rendered frame.
    pub fn request_title_focus(&mut self) {
        self.focus_title_requested = true;
    }

    /// Returns `true` when the tag inspector currently owns an active text input focus (or has a
    /// pending focus request) so global shortcuts (`Ctrl+Z`, single-key commands, `Delete`, etc.)
    /// never hijack typing.
    pub const fn has_active_text_editor(&self) -> bool {
        self.title_was_focused || self.focus_title_requested
    }

    /// Returns `true` when the live title draft differs from the last persisted baseline.
    pub fn has_dirty_edits(&self) -> bool {
        self.tag_id.is_some() && self.title_draft != self.last_synced_title
    }

    /// Clears focus-tracking flags (e.g. when the tag inspector panel is hidden or switched away).
    pub fn clear_focus_flags(&mut self) {
        self.title_was_focused = false;
        self.focus_title_requested = false;
    }

    /// Records a successfully persisted tag title in SQLite, advancing the saved baseline.
    pub fn mark_title_saved(&mut self, tag_id: Uuid, title: &str) {
        if self.tag_id == Some(tag_id) {
            self.title_draft = title.to_string();
            self.last_synced_title = title.to_string();
        }
    }

    /// Forces both live draft and baseline back to `title`.
    pub fn reset_title(&mut self, title: &str) {
        self.title_draft = title.to_string();
        self.last_synced_title = title.to_string();
    }

    /// Reverts uncommitted title typing back to `last_synced_title` (e.g. on `Escape`).
    pub fn revert_title_draft(&mut self) {
        self.title_draft = self.last_synced_title.clone();
    }

    /// Extracts any uncommitted dirty title edit as deferred [`TagInspectorAction`]s without
    /// advancing `last_synced_title` until persistence confirms via [`Self::mark_title_saved`].
    ///
    /// Call right before switching selected tags, leaving the Tags view, running Undo/Redo,
    /// or closing the window so zero keystrokes are ever lost.
    pub fn flush_pending_edits(&mut self) -> Vec<TagInspectorAction> {
        let Some(tag_id) = self.tag_id else {
            return Vec::new();
        };
        if self.title_draft == self.last_synced_title {
            return Vec::new();
        }

        let trimmed = self.title_draft.trim().to_string();
        if trimmed.is_empty() {
            self.title_draft = self.last_synced_title.clone();
            vec![TagInspectorAction::RevertEmptyTitle { tag_id }]
        } else if trimmed != self.last_synced_title {
            self.title_draft = trimmed.clone();
            vec![TagInspectorAction::UpdateTitle {
                tag_id,
                title: trimmed,
            }]
        } else {
            self.title_draft = self.last_synced_title.clone();
            Vec::new()
        }
    }
}

/// Read-only cached context passed into [`render_tag_inspector_panel`] on every frame.
pub struct TagInspectorContext<'a> {
    /// Currently inspected tag summary (including active remaining task count).
    pub selected_tag: &'a TagSummary,
    /// All active (non-deleted) tag summaries in the workspace, ordered deterministically by
    /// `sort_key ASC, created_at ASC, id ASC`.
    pub all_tags: &'a [TagSummary],
}

// ---------------------------------------------------------------------------
// 2. Pure Helpers: Exclusive Radio Badge & Anti-Cycle Parent Selector
// ---------------------------------------------------------------------------

/// Lightweight pure helper returning a single-choice visual marker (`Some("◉")`) when `tag` is a
/// direct child of an active mutually-exclusive parent tag (`children_mutually_exclusive == true`),
/// or `None` for regular multi-select tags (`OPT-20`).
///
/// Designed for zero-allocation integration inside tag pickers, inline chip popovers, and outline
/// rows alongside [`tag_picker_exclusive_badge_for_selection`].
pub fn tag_picker_exclusive_badge(tag: &Tag, all_tags: &[Tag]) -> Option<&'static str> {
    tag_picker_exclusive_badge_for_selection(tag, all_tags, true)
}

/// Selection-aware radio badge helper for tag pickers: returns `Some("◉")` when `tag` belongs to
/// an active mutually-exclusive parent group and `is_selected == true`, `Some("○")` when it
/// belongs to an exclusive group and `is_selected == false`, or `None` for regular tags.
pub fn tag_picker_exclusive_badge_for_selection(
    tag: &Tag,
    all_tags: &[Tag],
    is_selected: bool,
) -> Option<&'static str> {
    let by_id: HashMap<Uuid, &Tag> = all_tags.iter().map(|t| (t.id, t)).collect();
    exclusive_sibling_group_parent(tag, &by_id).map(|_| if is_selected { "◉" } else { "○" })
}

/// Convenience variant of [`tag_picker_exclusive_badge_for_selection`] operating directly on
/// `&[TagSummary]` slices cached by `FoveaApp` / `inspector.rs`.
pub fn tag_summary_exclusive_badge(
    tag: &Tag,
    all_tags: &[TagSummary],
    is_selected: bool,
) -> Option<&'static str> {
    let by_id: HashMap<Uuid, &Tag> = all_tags.iter().map(|s| (s.tag.id, &s.tag)).collect();
    exclusive_sibling_group_parent(tag, &by_id).map(|_| if is_selected { "◉" } else { "○" })
}

/// Collects `root_tag_id` together with every descendant tag ID in `all_tags` (cycle-safe).
pub fn collect_tag_subtree_ids(root_tag_id: Uuid, all_tags: &[TagSummary]) -> HashSet<Uuid> {
    let mut children_map: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for summary in all_tags {
        if let Some(pid) = summary.tag.parent_tag_id
            && pid != summary.tag.id
        {
            children_map.entry(pid).or_default().push(summary.tag.id);
        }
    }

    let mut subtree = HashSet::new();
    let mut stack = vec![root_tag_id];
    while let Some(current) = stack.pop() {
        if !subtree.insert(current) {
            continue;
        }
        if let Some(children) = children_map.get(&current) {
            for &child_id in children {
                stack.push(child_id);
            }
        }
    }
    subtree
}

/// Returns direct active child tags of `parent_tag_id` preserving `all_tags` deterministic order.
pub fn direct_child_tags(parent_tag_id: Uuid, all_tags: &[TagSummary]) -> Vec<&TagSummary> {
    all_tags
        .iter()
        .filter(|s| s.tag.parent_tag_id == Some(parent_tag_id) && s.tag.id != parent_tag_id)
        .collect()
}

/// Computes the height (in nodes, minimum 1) of the subtree rooted at `root_tag_id`.
fn tag_subtree_height(root_tag_id: Uuid, all_tags: &[TagSummary]) -> usize {
    let mut children_map: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for summary in all_tags {
        if let Some(pid) = summary.tag.parent_tag_id
            && pid != summary.tag.id
        {
            children_map.entry(pid).or_default().push(summary.tag.id);
        }
    }

    let mut max_height = 1usize;
    let mut visited = HashSet::new();
    let mut stack = vec![(root_tag_id, 1usize)];
    while let Some((node, depth)) = stack.pop() {
        if !visited.insert(node) {
            continue;
        }
        max_height = max_height.max(depth);
        if let Some(children) = children_map.get(&node) {
            for &child_id in children {
                stack.push((child_id, depth + 1));
            }
        }
    }
    max_height
}

/// Computes the ancestor chain depth (in nodes, minimum 1) from root down to `tag_id`.
fn tag_ancestor_depth(tag_id: Uuid, by_id: &HashMap<Uuid, &TagSummary>) -> usize {
    let mut depth = 0usize;
    let mut visited = HashSet::new();
    let mut cursor = Some(tag_id);
    while let Some(id) = cursor {
        if !visited.insert(id) {
            break;
        }
        let Some(summary) = by_id.get(&id) else {
            break;
        };
        depth += 1;
        cursor = summary.tag.parent_tag_id;
    }
    depth
}

/// Returns `true` iff `candidate_parent_id` is a valid, acyclic, depth-safe parent for
/// `target_tag_id` within `all_tags`.
pub fn is_valid_parent_tag_candidate(
    target_tag_id: Uuid,
    candidate_parent_id: Option<Uuid>,
    all_tags: &[TagSummary],
) -> bool {
    let Some(pid) = candidate_parent_id else {
        return true;
    };
    let by_id: HashMap<Uuid, &TagSummary> = all_tags.iter().map(|s| (s.tag.id, s)).collect();
    if !by_id.contains_key(&pid) {
        return false;
    }
    let forbidden = collect_tag_subtree_ids(target_tag_id, all_tags);
    if forbidden.contains(&pid) {
        return false;
    }
    let parent_depth = tag_ancestor_depth(pid, &by_id);
    let subtree_height = tag_subtree_height(target_tag_id, all_tags);
    parent_depth + subtree_height <= MAX_HIERARCHY_DEPTH
}

/// Builds `(Option<Uuid>, String)` options for the Tag Inspector's parent-tag dropdown, ordered
/// hierarchically with full breadcrumb paths while filtering out `target_tag_id`, all of its
/// descendants (anti-cycle protection), and any candidate that would exceed [`MAX_HIERARCHY_DEPTH`].
pub fn build_parent_tag_select_options(
    target_tag_id: Uuid,
    all_tags: &[TagSummary],
) -> Vec<(Option<Uuid>, String)> {
    let by_id: HashMap<Uuid, &TagSummary> = all_tags.iter().map(|s| (s.tag.id, s)).collect();
    let forbidden = collect_tag_subtree_ids(target_tag_id, all_tags);
    let subtree_height = tag_subtree_height(target_tag_id, all_tags);

    let mut options = Vec::with_capacity(all_tags.len() + 1);
    options.push((None, "无（顶层标签）".to_string()));

    let flat_rows = flatten_tag_outline(all_tags, &HashSet::new());
    for row in flat_rows {
        let candidate_id = row.tag_id;
        if forbidden.contains(&candidate_id) {
            continue;
        }
        let Some(summary) = by_id.get(&candidate_id) else {
            continue;
        };
        let parent_depth = tag_ancestor_depth(candidate_id, &by_id);
        if parent_depth + subtree_height > MAX_HIERARCHY_DEPTH {
            continue;
        }

        let mut parts = tag_ancestor_breadcrumb_path(all_tags, candidate_id);
        parts.push(summary.tag.title.clone());
        let mut label = parts.join(" / ");
        if summary.tag.children_mutually_exclusive {
            label.push_str("（互斥组）");
        }
        if summary.tag.status == TagStatus::OnHold {
            label.push_str("（搁置）");
        }
        options.push((Some(candidate_id), label));
    }

    options
}

// ---------------------------------------------------------------------------
// 3. Main Panel Renderer (4 Grouped OmniFocus-Styled Cards)
// ---------------------------------------------------------------------------

/// Renders the complete right-hand Tag Inspector panel using the current CPUI theme palette.
pub fn render_tag_inspector_panel(
    ui: &mut Ui<'_>,
    state: &mut TagInspectorState,
    ctx: &TagInspectorContext<'_>,
) -> Vec<TagInspectorAction> {
    let palette = Palette::from_theme(&ui.theme());
    render_tag_inspector_panel_with_palette(ui, &palette, state, ctx)
}

/// Renders the complete right-hand Tag Inspector panel reusing an already-resolved [`Palette`].
pub fn render_tag_inspector_panel_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut TagInspectorState,
    ctx: &TagInspectorContext<'_>,
) -> Vec<TagInspectorAction> {
    let mut actions = Vec::new();
    let tag = &ctx.selected_tag.tag;
    state.sync_from(tag);

    let tag_accent = if palette.is_dark {
        Color::hex(0xA78BFA)
    } else {
        COLOR_TAGS
    };
    let children = direct_child_tags(tag.id, ctx.all_tags);
    let ancestors = tag_ancestor_breadcrumb_path(ctx.all_tags, tag.id);
    let by_id: HashMap<Uuid, &Tag> = ctx.all_tags.iter().map(|s| (s.tag.id, &s.tag)).collect();
    let exclusive_parent_title: Option<&str> = exclusive_sibling_group_parent(tag, &by_id)
        .and_then(|pid| by_id.get(&pid))
        .map(|parent| parent.title.as_str());

    ui.column().fill().bg(palette.inspector_bg).children(|ui| {
        ui.scroll().fill().children(|ui| {
            ui.key(("tag_inspector", tag.id), |ui| {
                ui.column()
                    .w_fill()
                    .min_w(0)
                    .px(12)
                    .py(8)
                    .gap(8)
                    .children(|ui| {
                        // Card 1: Top title editing card
                        render_title_card(
                            ui,
                            palette,
                            tag_accent,
                            state,
                            ctx.selected_tag,
                            &ancestors,
                            exclusive_parent_title,
                            &mut actions,
                        );

                        // Card 2: Active / On Hold status card
                        render_status_card(ui, palette, tag, &mut actions);

                        // Card 3: Hierarchy & Mutually Exclusive children card (`OPT-20`)
                        render_hierarchy_and_exclusivity_card(
                            ui,
                            palette,
                            tag_accent,
                            tag,
                            ctx.all_tags,
                            &children,
                            &mut actions,
                        );

                        // Card 4: Overview stats & quick actions + destructive delete
                        render_overview_and_actions_card(
                            ui,
                            palette,
                            tag_accent,
                            ctx.selected_tag,
                            children.len(),
                            &mut actions,
                        );
                    });
            });
        });
    });

    actions
}

// ---------------------------------------------------------------------------
// Card 1: Top Title Editing Card
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn render_title_card(
    ui: &mut Ui<'_>,
    palette: &Palette,
    tag_accent: Color,
    state: &mut TagInspectorState,
    summary: &TagSummary,
    ancestors: &[String],
    exclusive_parent_title: Option<&str>,
    actions: &mut Vec<TagInspectorAction>,
) {
    let tag = &summary.tag;

    ui.column()
        .w_fill()
        .min_w(0)
        .p(8)
        .gap(5)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            // Card header row
            ui.row()
                .w_fill()
                .min_w(0)
                .justify_between()
                .items_center()
                .gap(6)
                .children(|ui| {
                    ui.row().gap(4).items_center().children(|ui| {
                        ui.icon(IconName::Tag).size(12).text_color(tag_accent);
                        ui.text("标签属性")
                            .text_size(11)
                            .font_medium()
                            .text_color(tag_accent);
                    });

                    if let Some(parent_title) = exclusive_parent_title {
                        let (_, pill_resp) = ui
                            .row()
                            .px(6)
                            .py(1)
                            .bg(tag_accent.alpha(if palette.is_dark { 0.20 } else { 0.12 }))
                            .border(1, tag_accent.alpha(0.38))
                            .rounded(999)
                            .children_with_response(|ui| {
                                ui.text("◉ 互斥子标签")
                                    .text_size(10.5)
                                    .font_medium()
                                    .text_color(tag_accent);
                            });
                        ui.tooltip(
                            &pill_resp,
                            format!(
                                "所属父标签「{parent_title}」已开启子标签互斥，同一任务在此组内仅保留一项"
                            ),
                        );
                    } else {
                        ui.text(format!("{} 个剩余任务", summary.active_task_count))
                            .text_size(11)
                            .text_color(palette.text_muted);
                    }
                });

            if !ancestors.is_empty() {
                ui.text(format!("上级：{}", ancestors.join(" / ")))
                    .w_fill()
                    .text_size(10.5)
                    .text_color(palette.text_muted)
                    .truncate();
            }

            // Title input: Escape reverts before rendering and bumps widget epoch so CPUI cleanly
            // drops focus and clears any stale caret/selection; Enter or blur commits non-empty title.
            let escaped = state.title_was_focused && is_escape_pressed(ui);
            if escaped {
                state.revert_title_draft();
                state.title_input_epoch = state.title_input_epoch.wrapping_add(1);
            }

            let resp = ui.key(("tag_inspector_title_input", tag.id, state.title_input_epoch), |ui| {
                ui.text_input(&mut state.title_draft)
                    .placeholder("输入标签名称…")
                    .aria_label("检查器标签名称")
                    .w_fill()
                    .response()
            });

            let just_focused = std::mem::take(&mut state.focus_title_requested);
            if just_focused {
                ui.focus(&resp);
            }

            let focused_now = (resp.focused() || just_focused) && !escaped;
            let blurred = state.title_was_focused && !focused_now;
            state.title_was_focused = focused_now;

            if !escaped && (resp.submitted() || blurred) {
                commit_tag_title(tag, state, actions);
            }
        });
}

fn commit_tag_title(
    tag: &Tag,
    state: &mut TagInspectorState,
    actions: &mut Vec<TagInspectorAction>,
) {
    let trimmed = state.title_draft.trim().to_string();
    if trimmed.is_empty() {
        state.reset_title(&tag.title);
        actions.push(TagInspectorAction::RevertEmptyTitle { tag_id: tag.id });
    } else if trimmed != tag.title {
        state.title_draft = trimmed.clone();
        actions.push(TagInspectorAction::UpdateTitle {
            tag_id: tag.id,
            title: trimmed,
        });
    } else {
        state.reset_title(&tag.title);
    }
}

// ---------------------------------------------------------------------------
// Card 2: Status Switching Card (`活跃` / `搁置`)
// ---------------------------------------------------------------------------

fn render_status_card(
    ui: &mut Ui<'_>,
    palette: &Palette,
    tag: &Tag,
    actions: &mut Vec<TagInspectorAction>,
) {
    let status_color = match tag.status {
        TagStatus::Active => palette.status_active,
        TagStatus::OnHold => palette.status_on_hold,
    };

    ui.column()
        .w_fill()
        .min_w(0)
        .p(8)
        .gap(6)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            ui.row()
                .w_fill()
                .min_w(0)
                .justify_between()
                .items_center()
                .gap(8)
                .children(|ui| {
                    section_heading(ui, palette, "状态");
                    ui.text(tag_status_label(tag.status))
                        .text_size(12)
                        .font_medium()
                        .text_color(status_color);
                });

            if let Some(next_status) = tag_status_segmented_control(ui, palette, tag.status)
                && next_status != tag.status
            {
                actions.push(TagInspectorAction::SetStatus {
                    tag_id: tag.id,
                    status: next_status,
                });
            }

            let (hint_text, hint_color) = match tag.status {
                TagStatus::Active => (
                    "搁置标签下的任务在「仅可执行」视图中暂不露出，切为搁置可暂缓该类任务。",
                    palette.text_muted,
                ),
                TagStatus::OnHold => (
                    "当前已搁置：此标签下的任务在「仅可执行」视图中暂不露出，切回「活跃」即恢复。",
                    palette.status_on_hold,
                ),
            };
            ui.text(hint_text)
                .w_fill()
                .text_size(10.5)
                .text_color(hint_color);
        });
}

fn tag_status_segmented_control(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: TagStatus,
) -> Option<TagStatus> {
    const SEGMENTS: [(TagStatus, &str, &str, &str); 2] = [
        (
            TagStatus::Active,
            "活跃",
            "检查器标签状态：活跃",
            "设为活跃：关联任务正常参与可执行筛选",
        ),
        (
            TagStatus::OnHold,
            "搁置",
            "检查器标签状态：搁置",
            "设为搁置：关联任务在「仅可执行」视图中暂不露出",
        ),
    ];

    let mut chosen = None;
    ui.row()
        .w_fill()
        .h(28)
        .p(2)
        .bg(palette.inspector_field_bg)
        .rounded(7)
        .items_center()
        .children(|ui| {
            for (idx, &(status, label, aria, tip)) in SEGMENTS.iter().enumerate() {
                if idx > 0 {
                    ui.container(Style::default().w(1).h(14).bg(COLOR_TRANSPARENT));
                }
                if segment_text_button(
                    ui,
                    palette,
                    label,
                    aria,
                    tip,
                    status == current,
                    false,
                    104.0,
                    24.0,
                ) {
                    chosen = Some(status);
                }
            }
        });
    chosen
}

// ---------------------------------------------------------------------------
// Card 3: Hierarchy & Mutually Exclusive Rules Card (`OPT-20`)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn render_hierarchy_and_exclusivity_card(
    ui: &mut Ui<'_>,
    palette: &Palette,
    tag_accent: Color,
    tag: &Tag,
    all_tags: &[TagSummary],
    children: &[&TagSummary],
    actions: &mut Vec<TagInspectorAction>,
) {
    ui.column()
        .w_fill()
        .min_w(0)
        .p(8)
        .gap(7)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            // Card header
            ui.row()
                .w_fill()
                .min_w(0)
                .justify_between()
                .items_center()
                .gap(8)
                .children(|ui| {
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .gap(5)
                        .items_center()
                        .children(|ui| {
                            ui.icon(IconName::ListTree).size(13).text_color(tag_accent);
                            ui.text("层级与互斥规则")
                                .w_fill()
                                .text_size(13)
                                .font_semibold()
                                .text_color(palette.text_primary)
                                .truncate();
                        });
                    ui.text(if tag.children_mutually_exclusive {
                        "已开启互斥"
                    } else {
                        "常规多选"
                    })
                    .text_size(11)
                    .font_medium()
                    .text_color(if tag.children_mutually_exclusive {
                        tag_accent
                    } else {
                        palette.text_muted
                    });
                });

            // Parent tag selector (with built-in ancestor anti-cycle filter)
            ui.column().w_fill().min_w(0).gap(4).children(|ui| {
                ui.text("所属父标签")
                    .text_size(11.5)
                    .font_medium()
                    .text_color(palette.text_secondary);

                let parent_options = build_parent_tag_select_options(tag.id, all_tags);
                let mut selected_parent = tag.parent_tag_id;
                let resp = ui
                    .select(&mut selected_parent, &parent_options)
                    .small()
                    .w_fill()
                    .aria_label("检查器所属父标签")
                    .response();

                if resp.changed()
                    && selected_parent != tag.parent_tag_id
                    && is_valid_parent_tag_candidate(tag.id, selected_parent, all_tags)
                {
                    actions.push(TagInspectorAction::SetParentTag {
                        tag_id: tag.id,
                        parent_tag_id: selected_parent,
                    });
                }
            });

            inspector_divider(ui, palette);

            // `子标签互斥` switch capsule (`children_mutually_exclusive`)
            if mutually_exclusive_switch_row(
                ui,
                palette,
                tag_accent,
                tag.children_mutually_exclusive,
            ) {
                actions.push(TagInspectorAction::SetChildrenMutuallyExclusive {
                    tag_id: tag.id,
                    mutually_exclusive: !tag.children_mutually_exclusive,
                });
            }

            // Direct child tag capsule preview
            if !children.is_empty() {
                ui.column().w_fill().min_w(0).gap(5).children(|ui| {
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .justify_between()
                        .items_center()
                        .gap(6)
                        .children(|ui| {
                            ui.text(format!("直接子标签（{}）", children.len()))
                                .text_size(11)
                                .font_medium()
                                .text_color(palette.text_secondary);
                            if tag.children_mutually_exclusive {
                                ui.text("◉ 单选组")
                                    .text_size(10.5)
                                    .font_semibold()
                                    .text_color(tag_accent);
                            }
                        });

                    ui.flow().w_fill().gap(5).items_center().children(|ui| {
                        for child in children {
                            if child_tag_preview_pill(
                                ui,
                                palette,
                                tag_accent,
                                child,
                                tag.children_mutually_exclusive,
                            ) {
                                actions.push(TagInspectorAction::SelectTag {
                                    tag_id: child.tag.id,
                                });
                            }
                        }
                    });
                });
            } else if tag.children_mutually_exclusive {
                ui.text("暂无直接子标签，点击下方「+ 新建子标签」即可创建互斥选项。")
                    .w_fill()
                    .text_size(10.5)
                    .text_color(palette.text_muted);
            }
        });
}

fn mutually_exclusive_switch_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    active: bool,
) -> bool {
    const TRACK_W: f32 = 30.0;
    const TRACK_H: f32 = 16.0;
    const KNOB_SIZE: f32 = 12.0;

    let aria_val = if active { "已开启" } else { "已关闭" };
    let base_bg = if active {
        accent.alpha(if palette.is_dark { 0.14 } else { 0.09 })
    } else {
        palette.inspector_pill_bg
    };
    let hover_bg = if active {
        accent.alpha(if palette.is_dark { 0.20 } else { 0.14 })
    } else {
        palette.inspector_seg_hover_bg
    };
    let pressed_bg = if active {
        accent.alpha(if palette.is_dark { 0.26 } else { 0.19 })
    } else {
        palette.inspector_seg_pressed_bg
    };

    let (switch_activated, card_resp) = ui
        .column()
        .w_fill()
        .min_w(0)
        .px(8)
        .py(7)
        .gap(5)
        .bg(base_bg)
        .hover(|s| s.bg(hover_bg))
        .active(|s| s.bg(pressed_bg))
        .rounded(6)
        .children_with_response(|ui| {
            let switch_activated = ui
                .row()
                .w_fill()
                .min_w(0)
                .justify_between()
                .items_center()
                .gap(12)
                .children(|ui| {
                    ui.column().w_fill().min_w(0).children(|ui| {
                        ui.text("子标签互斥")
                            .w_fill()
                            .text_size(12)
                            .font_semibold()
                            .text_color(palette.text_primary);
                    });

                    let switch_resp =
                        focusable_button_canvas(ui, TRACK_W, TRACK_H, &[Key::Space, Key::Enter])
                            .aria_role(Role::Switch)
                            .aria_label("子标签互斥")
                            .aria_value(aria_val)
                            .rounded(TRACK_H / 2.0)
                            .paint(|p| {
                                let track_color = if active {
                                    accent
                                } else {
                                    palette.inspector_seg_divider
                                };
                                p.rounded(
                                    Rect::new(0.0, 0.0, TRACK_W, TRACK_H),
                                    TRACK_H / 2.0,
                                    track_color,
                                );
                                let knob_x = if active {
                                    TRACK_W - KNOB_SIZE - 2.0
                                } else {
                                    2.0
                                };
                                p.rounded(
                                    Rect::new(knob_x, 2.0, KNOB_SIZE, KNOB_SIZE),
                                    KNOB_SIZE / 2.0,
                                    COLOR_WHITE,
                                );
                            });
                    if switch_resp.hovered() {
                        ui.set_cursor(CursorIcon::Pointer);
                    }
                    ui.tooltip(&switch_resp, EXCLUSIVE_CHILDREN_HELP_TEXT);
                    canvas_activated(ui, &switch_resp, false)
                });

            ui.column().w_fill().min_w(0).children(|ui| {
                ui.text(EXCLUSIVE_CHILDREN_HELP_TEXT)
                    .w_fill()
                    .text_size(10.5)
                    .text_color(palette.text_muted);
            });

            switch_activated
        });

    if card_resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&card_resp, EXCLUSIVE_CHILDREN_HELP_TEXT);
    switch_activated || card_resp.clicked()
}

fn child_tag_preview_pill(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    child: &TagSummary,
    exclusive: bool,
) -> bool {
    let is_on_hold = child.tag.status == TagStatus::OnHold;
    let display = if exclusive {
        if is_on_hold {
            format!("◉ {} · 搁置", child.tag.title)
        } else {
            format!("◉ {}", child.tag.title)
        }
    } else if is_on_hold {
        format!("{} · 搁置", child.tag.title)
    } else {
        child.tag.title.clone()
    };

    let bg = if exclusive {
        accent.alpha(if palette.is_dark { 0.16 } else { 0.10 })
    } else {
        palette.inspector_pill_bg
    };
    let hover_bg = if exclusive {
        accent.alpha(if palette.is_dark { 0.24 } else { 0.16 })
    } else {
        palette.inspector_seg_hover_bg
    };
    let pressed_bg = if exclusive {
        accent.alpha(if palette.is_dark { 0.30 } else { 0.22 })
    } else {
        palette.inspector_seg_pressed_bg
    };
    let border = if exclusive {
        accent.alpha(0.36)
    } else {
        palette.inspector_border
    };
    let fg = if is_on_hold {
        palette.status_on_hold
    } else if exclusive {
        accent
    } else {
        palette.text_primary
    };

    let aria = format!("查看子标签：{}", child.tag.title);
    let tip = format!(
        "点击检视子标签「{}」（{} 项关联任务）",
        child.tag.title, child.active_task_count
    );

    // Estimate crisp capsule width from character width (CJK ≈ 11px, ASCII ≈ 6.5px) + padding.
    let estimated_text_w: f32 = display
        .chars()
        .map(|c| if c.is_ascii() { 6.5 } else { 11.5 })
        .sum();
    let pill_w = (estimated_text_w + 16.0).clamp(38.0, 220.0);
    const PILL_H: f32 = 22.0;

    ui.key(("tag_inspector_child_pill", child.tag.id), |ui| {
        let resp = focusable_button_canvas(ui, pill_w, PILL_H, &[Key::Space, Key::Enter])
            .aria_role(Role::Button)
            .aria_label(&aria)
            .aria_value(&display)
            .rounded(PILL_H / 2.0)
            .paint(|p| {
                let hovered = p.response().hovered();
                let pressed = p.response().pressed();
                let fill = if pressed {
                    pressed_bg
                } else if hovered {
                    hover_bg
                } else {
                    bg
                };
                p.rounded(Rect::new(0.0, 0.0, pill_w, PILL_H), PILL_H / 2.0, border);
                p.rounded(
                    Rect::new(1.0, 1.0, pill_w - 2.0, PILL_H - 2.0),
                    (PILL_H - 2.0) / 2.0,
                    palette.inspector_card_bg,
                );
                p.rounded(
                    Rect::new(1.0, 1.0, pill_w - 2.0, PILL_H - 2.0),
                    (PILL_H - 2.0) / 2.0,
                    fill,
                );

                let font = Font::ui(11.0).weight(FontWeight::MEDIUM);
                let tw = p.measure(font, &display);
                let tx = ((pill_w - tw) / 2.0).max(6.0);
                let ty = ((PILL_H - 13.0) / 2.0).max(2.0);
                p.text(font, (tx, ty), &display, fg);
            });
        if resp.hovered() {
            ui.set_cursor(CursorIcon::Pointer);
        }
        ui.tooltip(&resp, &tip);
        canvas_activated(ui, &resp, false)
    })
}

// ---------------------------------------------------------------------------
// Card 4: Association Overview, Quick Actions & Delete Card
// ---------------------------------------------------------------------------

fn render_overview_and_actions_card(
    ui: &mut Ui<'_>,
    palette: &Palette,
    tag_accent: Color,
    summary: &TagSummary,
    direct_child_count: usize,
    actions: &mut Vec<TagInspectorAction>,
) {
    let tag_id = summary.tag.id;

    ui.column()
        .w_fill()
        .min_w(0)
        .p(8)
        .gap(7)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            section_heading(ui, palette, "关联概览与操作");

            ui.column().w_fill().min_w(0).gap(4).children(|ui| {
                overview_kv_row(
                    ui,
                    palette,
                    "直接子标签",
                    format!("{direct_child_count} 个"),
                );
                overview_kv_row(
                    ui,
                    palette,
                    "关联剩余任务",
                    format!("{} 项", summary.active_task_count),
                );
            });

            inspector_divider(ui, palette);

            // Quick creation buttons: `+ 新建子标签` and `+ 新建动作`
            ui.row()
                .w_fill()
                .min_w(0)
                .gap(6)
                .items_center()
                .children(|ui| {
                    if quick_action_button(
                        ui,
                        palette,
                        IconName::Plus,
                        "+ 新建子标签",
                        "在此标签下新建子标签",
                        "在当前标签下新建一个直接子标签",
                        tag_accent,
                        false,
                    ) {
                        actions.push(TagInspectorAction::CreateChildTag {
                            parent_tag_id: tag_id,
                        });
                    }

                    if quick_action_button(
                        ui,
                        palette,
                        IconName::Plus,
                        "+ 新建动作",
                        "在此标签下新建动作",
                        "新建一条已关联此标签的待办动作",
                        tag_accent,
                        false,
                    ) {
                        actions.push(TagInspectorAction::CreateTaskWithTag { tag_id });
                    }
                });

            // Bottom destructive delete button
            if quick_action_button(
                ui,
                palette,
                IconName::Trash,
                "删除标签",
                "删除标签",
                "删除此标签（其直接子标签将提升至上一层级，支持撤销）",
                palette.overdue,
                true,
            ) {
                actions.push(TagInspectorAction::DeleteTag { tag_id });
            }
        });
}

fn overview_kv_row(ui: &mut Ui<'_>, palette: &Palette, label: &str, value: String) {
    ui.row()
        .w_fill()
        .min_w(0)
        .justify_between()
        .items_center()
        .gap(8)
        .children(|ui| {
            ui.text(label)
                .text_size(12)
                .text_color(palette.text_secondary);
            ui.text(&value)
                .text_size(12)
                .font_medium()
                .text_color(palette.text_primary);
        });
}

#[allow(clippy::too_many_arguments)]
fn quick_action_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    icon: IconName,
    label: &str,
    aria_label: &str,
    tooltip: &str,
    accent: Color,
    destructive: bool,
) -> bool {
    const HEIGHT: f32 = 28.0;
    let resp = focusable_button_canvas(ui, Sizing::FILL, HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(label)
        .rounded(6)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { 112.0 };
            let h = if raw_h > 1.0 { raw_h } else { HEIGHT };
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();

            let (bg, border, fg) = if destructive {
                let fill = if pressed {
                    accent.alpha(if palette.is_dark { 0.28 } else { 0.20 })
                } else if hovered {
                    accent.alpha(if palette.is_dark { 0.20 } else { 0.14 })
                } else {
                    accent.alpha(if palette.is_dark { 0.13 } else { 0.08 })
                };
                (fill, Some(accent.alpha(0.38)), accent)
            } else {
                let fill = if pressed {
                    accent.alpha(if palette.is_dark { 0.24 } else { 0.18 })
                } else if hovered {
                    accent.alpha(if palette.is_dark { 0.18 } else { 0.13 })
                } else {
                    accent.alpha(if palette.is_dark { 0.12 } else { 0.08 })
                };
                (fill, None, accent)
            };

            if let Some(border_color) = border {
                p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, border_color);
                p.rounded(
                    Rect::new(1.0, 1.0, (w - 2.0).max(0.0), (h - 2.0).max(0.0)),
                    5.0,
                    palette.inspector_card_bg,
                );
                p.rounded(
                    Rect::new(1.0, 1.0, (w - 2.0).max(0.0), (h - 2.0).max(0.0)),
                    5.0,
                    bg,
                );
            } else {
                p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, bg);
            }

            let font = Font::ui(11.5).weight(FontWeight::MEDIUM);
            let tw = p.measure(font, label);
            let show_icon = destructive || w >= tw + 24.0;
            if show_icon {
                let icon_size = 12.0;
                let gap = 4.0;
                let total_w = icon_size + gap + tw;
                let start_x = ((w - total_w) / 2.0).max(6.0);
                p.icon(
                    icon,
                    Rect::new(start_x, (h - icon_size) / 2.0, icon_size, icon_size),
                    fg,
                );
                p.text(
                    font,
                    (start_x + icon_size + gap, ((h - 13.0) / 2.0).max(2.0)),
                    label,
                    fg,
                );
            } else {
                let tx = ((w - tw) / 2.0).max(4.0);
                p.text(font, (tx, ((h - 13.0) / 2.0).max(2.0)), label, fg);
            }
        });

    if resp.rect().w <= 0.0 {
        ui.request_repaint();
    }
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, false)
}

// ---------------------------------------------------------------------------
// 4. Shared Micro-Widgets & Keyboard Helpers
// ---------------------------------------------------------------------------

fn section_heading(ui: &mut Ui<'_>, palette: &Palette, title: &str) {
    ui.text(title)
        .text_size(13)
        .font_semibold()
        .text_color(palette.text_primary);
}

fn inspector_divider(ui: &mut Ui<'_>, palette: &Palette) {
    ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));
}

#[allow(clippy::too_many_arguments)]
fn segment_text_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    text: &str,
    aria_label: &str,
    tooltip: &str,
    active: bool,
    disabled: bool,
    fallback_w: f32,
    height: f32,
) -> bool {
    let resp = focusable_button_canvas(ui, Sizing::FILL, height, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if active { "已选中" } else { text })
        .rounded(5)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { fallback_w };
            let h = if raw_h > 1.0 { raw_h } else { height };
            let hovered = !disabled && p.response().hovered();
            let pressed = !disabled && p.response().pressed();
            if active {
                p.rounded(
                    Rect::new(0.0, 0.0, w, h),
                    5.0,
                    palette.inspector_seg_active_bg,
                );
            } else if pressed {
                p.rounded(
                    Rect::new(0.0, 0.0, w, h),
                    5.0,
                    palette.inspector_seg_pressed_bg,
                );
            } else if hovered {
                p.rounded(
                    Rect::new(0.0, 0.0, w, h),
                    5.0,
                    palette.inspector_seg_hover_bg,
                );
            }

            let fg = if disabled {
                palette.toolbar_icon_muted
            } else if active {
                palette.inspector_seg_active_fg
            } else {
                palette.text_primary
            };
            let font = if active {
                Font::ui(11.5).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(11.5).weight(FontWeight::MEDIUM)
            };
            let tw = p.measure(font, text);
            let tx = ((w - tw) / 2.0).max(2.0);
            let ty = ((h - 13.0) / 2.0).max(2.0);
            p.text(font, (tx, ty), text, fg);
        });
    if resp.rect().w <= 0.0 {
        ui.request_repaint();
    }
    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, disabled)
}

fn is_escape_pressed(ui: &Ui<'_>) -> bool {
    ui.input().keys.contains(&Key::Escape)
        || ui
            .input()
            .shortcuts
            .iter()
            .any(|s| s.key == KeyCode::Named(Key::Escape))
}

// ---------------------------------------------------------------------------
// 5. Unit & CPUI Offscreen Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{App, Context, Key, Locale, Offscreen, Shortcut, Theme, Ui};
    use fovea_core::{Tag, TagStatus, TagSummary, UtcTimestamp};
    use uuid::Uuid;

    use crate::theme::{fovea_dark_theme, fovea_light_theme};

    use super::{
        EXCLUSIVE_CHILDREN_HELP_TEXT, TagInspectorAction, TagInspectorContext, TagInspectorState,
        build_parent_tag_select_options, collect_tag_subtree_ids, direct_child_tags,
        is_valid_parent_tag_candidate, render_tag_inspector_panel, tag_picker_exclusive_badge,
        tag_picker_exclusive_badge_for_selection, tag_summary_exclusive_badge,
    };

    fn make_tag(
        title: &str,
        parent_tag_id: Option<Uuid>,
        status: TagStatus,
        children_mutually_exclusive: bool,
        sort_key: &str,
    ) -> Tag {
        let ts = UtcTimestamp::parse("2026-12-08T10:00:00.000Z").unwrap();
        Tag {
            id: Uuid::new_v4(),
            title: title.to_string(),
            sort_key: sort_key.to_string(),
            parent_tag_id,
            status,
            children_mutually_exclusive,
            created_at: ts.clone(),
            modified_at: ts,
            deleted_at: None,
        }
    }

    fn make_summary(tag: Tag, active_task_count: u64) -> TagSummary {
        TagSummary {
            tag,
            active_task_count,
        }
    }

    struct TagInspectorHarness {
        width: f32,
        height: f32,
        state: TagInspectorState,
        all_tags: Vec<TagSummary>,
        selected_idx: usize,
        actions: Vec<TagInspectorAction>,
    }

    impl TagInspectorHarness {
        fn sample(width: f32, height: f32) -> Self {
            let energy = make_tag("精力", None, TagStatus::Active, true, "a0");
            let high = make_tag("高", Some(energy.id), TagStatus::Active, false, "a0");
            let mid = make_tag("中", Some(energy.id), TagStatus::Active, false, "a1");
            let low = make_tag("低", Some(energy.id), TagStatus::OnHold, false, "a2");
            let place = make_tag("地点", None, TagStatus::Active, false, "a1");
            let office = make_tag("办公室", Some(place.id), TagStatus::Active, false, "a0");

            Self {
                width,
                height,
                state: TagInspectorState::default(),
                all_tags: vec![
                    make_summary(energy, 4),
                    make_summary(high, 2),
                    make_summary(mid, 1),
                    make_summary(low, 1),
                    make_summary(place, 3),
                    make_summary(office, 3),
                ],
                selected_idx: 0,
                actions: Vec::new(),
            }
        }

        fn selected_tag(&self) -> &Tag {
            &self.all_tags[self.selected_idx].tag
        }

        fn apply_emitted(&mut self, emitted: &[TagInspectorAction]) {
            for action in emitted {
                match action {
                    TagInspectorAction::UpdateTitle { tag_id, title } => {
                        if let Some(summary) =
                            self.all_tags.iter_mut().find(|s| s.tag.id == *tag_id)
                        {
                            summary.tag.title = title.clone();
                            self.state.mark_title_saved(*tag_id, title);
                        }
                    }
                    TagInspectorAction::SetStatus { tag_id, status } => {
                        if let Some(summary) =
                            self.all_tags.iter_mut().find(|s| s.tag.id == *tag_id)
                        {
                            summary.tag.status = *status;
                        }
                    }
                    TagInspectorAction::SetParentTag {
                        tag_id,
                        parent_tag_id,
                    } => {
                        if let Some(summary) =
                            self.all_tags.iter_mut().find(|s| s.tag.id == *tag_id)
                        {
                            summary.tag.parent_tag_id = *parent_tag_id;
                        }
                    }
                    TagInspectorAction::SetChildrenMutuallyExclusive {
                        tag_id,
                        mutually_exclusive,
                    } => {
                        if let Some(summary) =
                            self.all_tags.iter_mut().find(|s| s.tag.id == *tag_id)
                        {
                            summary.tag.children_mutually_exclusive = *mutually_exclusive;
                        }
                    }
                    TagInspectorAction::SelectTag { tag_id } => {
                        if let Some(idx) = self.all_tags.iter().position(|s| s.tag.id == *tag_id) {
                            self.selected_idx = idx;
                        }
                    }
                    TagInspectorAction::RevertEmptyTitle { .. }
                    | TagInspectorAction::CreateChildTag { .. }
                    | TagInspectorAction::CreateTaskWithTag { .. }
                    | TagInspectorAction::DeleteTag { .. } => {}
                }
            }
        }
    }

    impl App for TagInspectorHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let selected = &self.all_tags[self.selected_idx];
            let ctx = TagInspectorContext {
                selected_tag: selected,
                all_tags: &self.all_tags,
            };
            let emitted = ui
                .column()
                .w(self.width)
                .h(self.height)
                .children(|ui| render_tag_inspector_panel(ui, &mut self.state, &ctx));
            self.apply_emitted(&emitted);
            self.actions.extend(emitted);
        }
    }

    fn new_headless_context(theme: Theme) -> Context {
        let mut ctx = Context::new(theme);
        ctx.set_locale(Locale::zh_cn());
        ctx
    }

    fn find_node_bounds(ctx: &Context, role: Role, label: &str) -> Option<AccessRect> {
        let tree = ctx.accessibility();
        tree.nodes
            .iter()
            .find(|(_, node)| node.role() == role && node.label() == Some(label))
            .and_then(|(_, node)| node.bounds())
    }

    fn find_node_value(ctx: &Context, role: Role, label: &str) -> Option<String> {
        let tree = ctx.accessibility();
        tree.nodes
            .iter()
            .find(|(_, node)| node.role() == role && node.label() == Some(label))
            .and_then(|(_, node)| node.value().map(str::to_string))
    }

    fn has_label_text(ctx: &Context, text: &str) -> bool {
        let tree = ctx.accessibility();
        tree.nodes
            .iter()
            .any(|(_, node)| node.role() == Role::Label && node.value() == Some(text))
    }

    fn settle_frames(ctx: &mut Context, target: &mut Offscreen, app: &mut TagInspectorHarness) {
        ctx.input.pointer = None;
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.input.down = false;
        for _ in 0..8 {
            let out = ctx.frame(target, app);
            assert!(out.drawn);
            if !out.repaint {
                break;
            }
        }
    }

    fn click_node(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut TagInspectorHarness,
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
        ctx.input.pointer = None;
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.input.down = false;
        assert!(ctx.frame(target, app).drawn);
    }

    #[test]
    fn tag_picker_exclusive_badge_identifies_direct_exclusive_children_only() {
        let energy = make_tag("精力", None, TagStatus::Active, true, "a0");
        let high = make_tag("高", Some(energy.id), TagStatus::Active, false, "a0");
        let grandchild = make_tag("极高", Some(high.id), TagStatus::Active, false, "a0");
        let place = make_tag("地点", None, TagStatus::Active, false, "a1");
        let office = make_tag("办公室", Some(place.id), TagStatus::Active, false, "a0");

        let all = vec![
            energy.clone(),
            high.clone(),
            grandchild.clone(),
            place.clone(),
            office.clone(),
        ];

        assert_eq!(tag_picker_exclusive_badge(&high, &all), Some("◉"));
        assert_eq!(
            tag_picker_exclusive_badge_for_selection(&high, &all, true),
            Some("◉")
        );
        assert_eq!(
            tag_picker_exclusive_badge_for_selection(&high, &all, false),
            Some("○")
        );
        assert_eq!(tag_picker_exclusive_badge(&energy, &all), None);
        assert_eq!(tag_picker_exclusive_badge(&grandchild, &all), None);
        assert_eq!(tag_picker_exclusive_badge(&office, &all), None);

        let summaries: Vec<TagSummary> = all.into_iter().map(|t| make_summary(t, 0)).collect();
        assert_eq!(
            tag_summary_exclusive_badge(&high, &summaries, true),
            Some("◉")
        );
        assert_eq!(
            tag_summary_exclusive_badge(&high, &summaries, false),
            Some("○")
        );
        assert_eq!(tag_summary_exclusive_badge(&office, &summaries, true), None);
    }

    #[test]
    fn parent_tag_select_options_prevent_self_descendant_and_depth_limit_cycles() {
        let root_a = make_tag("工作", None, TagStatus::Active, false, "a0");
        let child_a1 = make_tag("开发", Some(root_a.id), TagStatus::Active, true, "a0");
        let grand_a1 = make_tag("后端", Some(child_a1.id), TagStatus::Active, false, "a0");
        let root_b = make_tag("生活", None, TagStatus::OnHold, false, "a1");

        let all = vec![
            make_summary(root_a.clone(), 0),
            make_summary(child_a1.clone(), 0),
            make_summary(grand_a1.clone(), 0),
            make_summary(root_b.clone(), 0),
        ];

        // Subtree of `工作` includes itself, `开发`, and `后端`.
        let subtree = collect_tag_subtree_ids(root_a.id, &all);
        assert!(subtree.contains(&root_a.id));
        assert!(subtree.contains(&child_a1.id));
        assert!(subtree.contains(&grand_a1.id));
        assert!(!subtree.contains(&root_b.id));

        let opts = build_parent_tag_select_options(root_a.id, &all);
        let opt_ids: Vec<Option<Uuid>> = opts.iter().map(|(id, _)| *id).collect();
        assert_eq!(opt_ids, vec![None, Some(root_b.id)]);
        assert_eq!(opts[0].1, "无（顶层标签）");
        assert_eq!(opts[1].1, "生活（搁置）");

        assert!(!is_valid_parent_tag_candidate(
            root_a.id,
            Some(root_a.id),
            &all
        ));
        assert!(!is_valid_parent_tag_candidate(
            root_a.id,
            Some(child_a1.id),
            &all
        ));
        assert!(!is_valid_parent_tag_candidate(
            root_a.id,
            Some(grand_a1.id),
            &all
        ));
        assert!(is_valid_parent_tag_candidate(
            root_a.id,
            Some(root_b.id),
            &all
        ));
        assert!(is_valid_parent_tag_candidate(root_a.id, None, &all));

        // For `生活`, `开发` is a valid parent and shows full breadcrumb + `（互斥组）`.
        let opts_b = build_parent_tag_select_options(root_b.id, &all);
        assert!(
            opts_b
                .iter()
                .any(|(id, label)| *id == Some(child_a1.id) && label == "工作 / 开发（互斥组）")
        );

        let direct = direct_child_tags(root_a.id, &all);
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].tag.id, child_a1.id);

        // Depth-limit guard: a chain at `MAX_HIERARCHY_DEPTH` cannot accept another subtree beneath its deepest leaf.
        let mut chain = Vec::with_capacity(fovea_core::MAX_HIERARCHY_DEPTH + 1);
        let mut parent = None;
        for level in 0..fovea_core::MAX_HIERARCHY_DEPTH {
            let t = make_tag(&format!("L{level}"), parent, TagStatus::Active, false, "a0");
            parent = Some(t.id);
            chain.push(make_summary(t, 0));
        }
        let deepest_id = parent.unwrap();
        let extra = make_tag("新增节点", None, TagStatus::Active, false, "a1");
        chain.push(make_summary(extra.clone(), 0));
        assert!(!is_valid_parent_tag_candidate(
            extra.id,
            Some(deepest_id),
            &chain
        ));
        let depth_opts = build_parent_tag_select_options(extra.id, &chain);
        assert!(!depth_opts.iter().any(|(id, _)| *id == Some(deepest_id)));
    }

    #[test]
    fn tag_inspector_state_flush_pending_edits_handles_rename_empty_and_escape_revert() {
        let tag = make_tag("精力", None, TagStatus::Active, true, "a0");
        let mut state = TagInspectorState::default();
        state.sync_from(&tag);
        assert!(!state.has_dirty_edits());
        assert!(!state.has_active_text_editor());

        // Rename draft with surrounding whitespace flushes trimmed `UpdateTitle`.
        state.title_draft = "  精力等级  ".to_string();
        assert!(state.has_dirty_edits());
        assert_eq!(
            state.flush_pending_edits(),
            vec![TagInspectorAction::UpdateTitle {
                tag_id: tag.id,
                title: "精力等级".to_string(),
            }]
        );
        state.mark_title_saved(tag.id, "精力等级");
        assert!(!state.has_dirty_edits());

        // Whitespace-only draft safely reverts and emits `RevertEmptyTitle`.
        state.title_draft = "   ".to_string();
        assert_eq!(
            state.flush_pending_edits(),
            vec![TagInspectorAction::RevertEmptyTitle { tag_id: tag.id }]
        );
        assert_eq!(state.title_draft, "精力等级");

        // Escape revert restores baseline cleanly.
        state.title_draft = "临时误改".to_string();
        state.revert_title_draft();
        assert_eq!(state.title_draft, "精力等级");
        assert!(state.flush_pending_edits().is_empty());

        // Focus request guards shortcuts via `has_active_text_editor`.
        state.request_title_focus();
        assert!(state.has_active_text_editor());
        state.clear_focus_flags();
        assert!(!state.has_active_text_editor());
    }

    #[test]
    fn offscreen_tag_inspector_rename_enter_blur_and_escape_revert() {
        let theme = fovea_light_theme();
        let mut ctx = new_headless_context(theme);
        let mut target = Offscreen::new(320.0, 680.0, 1.0).expect("offscreen init");
        let mut app = TagInspectorHarness::sample(320.0, 680.0);
        let tag_id = app.selected_tag().id;
        settle_frames(&mut ctx, &mut target, &mut app);

        // 1. Focus title input, type suffix, press Escape -> reverts & blurs cleanly without UpdateTitle.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::TextInput,
            "检查器标签名称",
        );
        assert!(app.state.has_active_text_editor());
        ctx.input.push_key(Key::End);
        ctx.input.text.push_str("误输入");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.state.title_draft, "精力误输入");

        ctx.input.shortcuts.push(Shortcut::new(Key::Escape));
        ctx.input.push_key(Key::Escape);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.state.title_draft, "精力");
        assert_eq!(app.selected_tag().title, "精力");
        assert!(!app.state.has_active_text_editor());
        assert!(
            !app.actions
                .iter()
                .any(|a| matches!(a, TagInspectorAction::UpdateTitle { .. })),
            "Escape must not emit UpdateTitle"
        );

        // 2. Focus via `request_title_focus`, move to End, append `等级`, press Enter -> commits `UpdateTitle`.
        app.state.request_title_focus();
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(app.state.has_active_text_editor());
        ctx.input.push_key(Key::End);
        ctx.input.text.push_str("等级");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert_eq!(app.selected_tag().title, "精力等级");
        assert!(app.actions.contains(&TagInspectorAction::UpdateTitle {
            tag_id,
            title: "精力等级".to_string(),
        }));

        // 3. Edit title again and blur by clicking status segment -> blur commits updated title.
        ctx.input.push_key(Key::End);
        ctx.input.text.push('组');
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.state.title_draft, "精力等级组");
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "检查器标签状态：活跃",
        );
        assert_eq!(app.selected_tag().title, "精力等级组");
        assert!(app.actions.contains(&TagInspectorAction::UpdateTitle {
            tag_id,
            title: "精力等级组".to_string(),
        }));
    }

    #[test]
    fn offscreen_tag_inspector_switches_status_between_active_and_on_hold() {
        let theme = fovea_light_theme();
        let mut ctx = new_headless_context(theme);
        let mut target = Offscreen::new(320.0, 680.0, 1.0).expect("offscreen init");
        let mut app = TagInspectorHarness::sample(320.0, 680.0);
        let tag_id = app.selected_tag().id;
        settle_frames(&mut ctx, &mut target, &mut app);

        assert_eq!(app.selected_tag().status, TagStatus::Active);
        assert_eq!(
            find_node_value(&ctx, Role::Button, "检查器标签状态：活跃").as_deref(),
            Some("已选中")
        );

        // Click `搁置` segment
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "检查器标签状态：搁置",
        );
        assert_eq!(app.selected_tag().status, TagStatus::OnHold);
        assert_eq!(
            app.actions.last(),
            Some(&TagInspectorAction::SetStatus {
                tag_id,
                status: TagStatus::OnHold,
            })
        );
        assert_eq!(
            find_node_value(&ctx, Role::Button, "检查器标签状态：搁置").as_deref(),
            Some("已选中")
        );

        // Switch back to `活跃`
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "检查器标签状态：活跃",
        );
        assert_eq!(app.selected_tag().status, TagStatus::Active);
        assert_eq!(
            app.actions.last(),
            Some(&TagInspectorAction::SetStatus {
                tag_id,
                status: TagStatus::Active,
            })
        );
    }

    #[test]
    fn offscreen_tag_inspector_toggles_mutually_exclusive_switch_and_renders_child_pills() {
        let theme = fovea_dark_theme();
        let mut ctx = new_headless_context(theme);
        let mut target = Offscreen::new(320.0, 720.0, 1.0).expect("offscreen init");
        let mut app = TagInspectorHarness::sample(320.0, 720.0);
        let energy_id = app.selected_tag().id;
        let high_id = app.all_tags[1].tag.id;
        settle_frames(&mut ctx, &mut target, &mut app);

        // Initially exclusive is ON with 3 child pills (`高`, `中`, `低`).
        assert!(app.selected_tag().children_mutually_exclusive);
        assert_eq!(
            find_node_value(&ctx, Role::Switch, "子标签互斥").as_deref(),
            Some("已开启")
        );
        assert!(has_label_text(&ctx, EXCLUSIVE_CHILDREN_HELP_TEXT));
        assert_eq!(
            find_node_value(&ctx, Role::Button, "查看子标签：高").as_deref(),
            Some("◉ 高")
        );
        assert_eq!(
            find_node_value(&ctx, Role::Button, "查看子标签：中").as_deref(),
            Some("◉ 中")
        );
        assert_eq!(
            find_node_value(&ctx, Role::Button, "查看子标签：低").as_deref(),
            Some("◉ 低 · 搁置")
        );

        // Toggle switch OFF
        click_node(&mut ctx, &mut target, &mut app, Role::Switch, "子标签互斥");
        assert!(!app.selected_tag().children_mutually_exclusive);
        assert_eq!(
            app.actions.last(),
            Some(&TagInspectorAction::SetChildrenMutuallyExclusive {
                tag_id: energy_id,
                mutually_exclusive: false,
            })
        );
        assert_eq!(
            find_node_value(&ctx, Role::Switch, "子标签互斥").as_deref(),
            Some("已关闭")
        );

        // Toggle switch back ON
        click_node(&mut ctx, &mut target, &mut app, Role::Switch, "子标签互斥");
        assert!(app.selected_tag().children_mutually_exclusive);
        assert_eq!(
            find_node_value(&ctx, Role::Switch, "子标签互斥").as_deref(),
            Some("已开启")
        );

        // Clicking a child pill emits `SelectTag` and navigates to that child (`高`), which shows
        // the `◉ 互斥子标签` header badge because its parent `精力` is mutually exclusive.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "查看子标签：高",
        );
        assert_eq!(app.selected_tag().id, high_id);
        assert!(has_label_text(&ctx, "◉ 互斥子标签"));
    }

    #[test]
    fn offscreen_tag_inspector_emits_quick_actions_and_delete_button() {
        let theme = fovea_light_theme();
        let mut ctx = new_headless_context(theme);
        let mut target = Offscreen::new(320.0, 720.0, 1.0).expect("offscreen init");
        let mut app = TagInspectorHarness::sample(320.0, 720.0);
        let tag_id = app.selected_tag().id;
        settle_frames(&mut ctx, &mut target, &mut app);

        assert!(has_label_text(&ctx, "3 个"));
        assert!(has_label_text(&ctx, "4 项"));

        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "在此标签下新建子标签",
        );
        assert_eq!(
            app.actions.last(),
            Some(&TagInspectorAction::CreateChildTag {
                parent_tag_id: tag_id,
            })
        );

        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "在此标签下新建动作",
        );
        assert_eq!(
            app.actions.last(),
            Some(&TagInspectorAction::CreateTaskWithTag { tag_id })
        );

        click_node(&mut ctx, &mut target, &mut app, Role::Button, "删除标签");
        assert_eq!(
            app.actions.last(),
            Some(&TagInspectorAction::DeleteTag { tag_id })
        );
    }

    #[test]
    fn offscreen_tag_inspector_150_dpi_light_and_dark_no_overflow_or_overlap() {
        for (theme_name, theme) in [("light", fovea_light_theme()), ("dark", fovea_dark_theme())] {
            for width in [268.0_f32, 320.0_f32] {
                let mut ctx = new_headless_context(theme);
                let mut target =
                    Offscreen::new(width, 760.0, 1.5).expect("150% DPI offscreen init");
                let mut app = TagInspectorHarness::sample(width, 760.0);
                settle_frames(&mut ctx, &mut target, &mut app);

                let required_nodes = [
                    (Role::TextInput, "检查器标签名称"),
                    (Role::Button, "检查器标签状态：活跃"),
                    (Role::Button, "检查器标签状态：搁置"),
                    (Role::ComboBox, "检查器所属父标签"),
                    (Role::Switch, "子标签互斥"),
                    (Role::Button, "在此标签下新建子标签"),
                    (Role::Button, "在此标签下新建动作"),
                    (Role::Button, "删除标签"),
                ];

                let mut bounds_map = Vec::new();
                for (role, label) in required_nodes {
                    let b = find_node_bounds(&ctx, role, label).unwrap_or_else(|| {
                        panic!("missing ({role:?}, '{label}') in {theme_name} at width {width}")
                    });
                    assert!(
                        b.x0 >= 0.0 && b.x1 <= f64::from(width) + 0.5,
                        "control '{label}' overflowed width {width} in {theme_name} at 150% DPI: {b:?}"
                    );
                    assert!(
                        (b.x1 - b.x0) >= 24.0 && (b.y1 - b.y0) >= 14.0,
                        "control '{label}' collapsed in {theme_name} at 150% DPI: {b:?}"
                    );
                    bounds_map.push((label, b));
                }

                // Status segments sit side-by-side without horizontal overlap.
                let active_b = bounds_map[1].1;
                let hold_b = bounds_map[2].1;
                assert!(
                    active_b.x1 <= hold_b.x0 + 0.5,
                    "status segments overlapped in {theme_name} at {width}: {active_b:?} vs {hold_b:?}"
                );

                // Quick action buttons sit side-by-side without overlap, above Delete button.
                let new_child_b = bounds_map[5].1;
                let new_task_b = bounds_map[6].1;
                let delete_b = bounds_map[7].1;
                assert!(
                    new_child_b.x1 <= new_task_b.x0 + 0.5,
                    "quick action buttons overlapped in {theme_name} at {width}: {new_child_b:?} vs {new_task_b:?}"
                );
                assert!(
                    delete_b.y0 >= new_child_b.y1 - 0.5,
                    "delete button overlapped quick actions in {theme_name} at {width}: {delete_b:?} vs {new_child_b:?}"
                );
            }
        }
    }

    #[test]
    fn offscreen_tag_inspector_30_frame_steady_state_zero_repaint() {
        for (theme_name, theme) in [("light", fovea_light_theme()), ("dark", fovea_dark_theme())] {
            let mut ctx = new_headless_context(theme);
            let mut target = Offscreen::new(320.0, 720.0, 1.0).expect("offscreen init");
            let mut app = TagInspectorHarness::sample(320.0, 720.0);
            settle_frames(&mut ctx, &mut target, &mut app);

            for frame_idx in 0..30 {
                let outcome = ctx.frame(&mut target, &mut app);
                assert!(
                    !outcome.repaint,
                    "tag inspector ({theme_name}) requested unexpected repaint on steady-state frame {frame_idx}"
                );
            }
        }
    }
}
