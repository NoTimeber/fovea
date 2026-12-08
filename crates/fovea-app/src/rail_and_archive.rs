//! Pinned custom perspectives on the left colored icon rail and independent reverse-chronological
//! "已完成" (Completed Archive) review stage (`OPT-16` / `F-55`).
//!
//! Renders strictly from in-memory state with zero SQLite I/O per frame and emits typed actions
//! for the enclosing desktop shell (`FoveaApp`) to execute and persist:
//!
//! 1. **Pinned Perspectives on Icon Rail** ([`PinnedRailState`], [`render_pinned_rail_items`],
//!    [`render_rail_extension_section`], [`render_perspective_pin_star_button`]):
//!    - Persists pinned perspective IDs (built-in「今天可做」and user custom perspectives) plus
//!      optional custom accent colors to SQLite `settings` under [`SETTING_PINNED_PERSPECTIVES`].
//!    - Derives deterministic, refined OmniFocus-inspired accents (teal, cyan, amber, emerald,
//!      rose-purple, indigo, coral) from perspective titles when no custom accent is chosen.
//!    - Exposes `Ctrl+8` / `Ctrl+9` shortcut slot resolution via
//!      [`PinnedRailState::pinned_at_shortcut_slot`].
//!    - Renders a subtle divider, pinned perspective tiles (with truncated micro-labels, top-right
//!      count capsules, active right-edge indicator bars, and right-click unpin), and the bottom
//!      emerald「已完成」archive entry tile.
//! 2. **Independent Completed Archive View** ([`CompletedArchiveState`],
//!    [`build_completed_archive_groups`], [`render_completed_archive_stage`], `F-55`):
//!    - Independent of the topbar `显示` availability filter: shows closed tasks ordered strictly
//!      in reverse chronological order by `completed_at` (falling back to `dropped_at` /
//!      `modified_at` for dropped items).
//!    - Automatically buckets history into「今天」「昨天」「本周早些时候」「本月早些时候」and
//!      reverse-chronological「YYYY 年 MM 月」sections relative to `today: NaiveDate`.
//!    - Supports `仅已完成` (default) vs `含已放弃` scope switching, in-view keyword filtering,
//!      collapsible time buckets, O(log G) viewport virtualization for 5,000+ archived tasks,
//!      unified [`completion_circle_button_with_spec`] reopening (`ReopenTask`), row selection,
//!      and right-click context menu triggers (`OpenContextMenu`).

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

use chrono::{
    DateTime, Datelike, Local, NaiveDate, NaiveDateTime, TimeDelta, TimeZone, Timelike, Utc,
};
use cpui::accesskit::Role;
use cpui::{Color, CursorIcon, Font, FontWeight, IconName, Key, Rect, Response, Style, Ui};
use fovea_core::{
    CoreResult, DOABLE_TODAY_TITLE, Storage, Task, TaskItemView, TaskLifecycleStatus, TaskUrgency,
    UtcTimestamp, matches_search_tokens,
};
use uuid::Uuid;

use crate::context_menu::{ContextMenuState, Point, context_menu_trigger_point};
use crate::multi_select::ClickModifiers;
use crate::note_links::{
    ExpandedNoteCardAction, ExpandedNotesState, extract_note_urls_from_opt,
    note_expand_toggle_button, render_inline_expanded_note_card_with_palette,
    render_note_link_pills_with_palette,
};
use crate::perspective_ui::{
    PerspectiveOutlineItem, PerspectiveSelection, built_in_today_accent, perspective_accent,
};
use crate::theme::{Palette, first_note_line};
use crate::widgets::{
    ICON_RAIL_WIDTH, StatusCircleSpec, canvas_activated, chevron_toggle_button,
    completion_circle_button_with_spec, focusable_button_canvas,
};

// ===========================================================================
// 1. Constants & Color Tokens
// ===========================================================================

/// SQLite `settings` key storing the ordered list of perspectives pinned to the left icon rail.
pub const SETTING_PINNED_PERSPECTIVES: &str = "pinned_rail_perspectives";

/// Signature emerald accent for the independent「已完成」Completed Archive view in Light theme.
pub const COLOR_COMPLETED_ARCHIVE: Color = Color::hex(0x10B981);

/// Signature bright emerald accent for the independent「已完成」Completed Archive view in Dark theme.
pub const COLOR_COMPLETED_ARCHIVE_DARK: Color = Color::hex(0x34D399);

/// Golden star color for active pin-to-rail toggles in Light theme.
const COLOR_PIN_STAR_LIGHT: Color = Color::hex(0xD97706);

/// Golden star color for active pin-to-rail toggles in Dark theme.
const COLOR_PIN_STAR_DARK: Color = Color::hex(0xFBBF24);

/// Logical height of each tile in the narrow left icon rail (matching `widgets::rail_nav_item`).
const RAIL_ITEM_HEIGHT: f32 = 60.0;

/// Default estimated heights for Completed Archive virtualized rows before live measurement.
const ARCHIVE_DEFAULT_HEADER_H: f32 = 38.0;
const ARCHIVE_DEFAULT_UNSELECTED_ROW_H: f32 = 58.0;
const ARCHIVE_DEFAULT_SELECTED_ROW_H: f32 = 96.0;
const ARCHIVE_VIRTUAL_OVERSCAN_ROWS: usize = 6;

/// Returns the emerald accent color for the Completed Archive entry and stage heading.
pub const fn completed_archive_accent(dark: bool) -> Color {
    if dark {
        COLOR_COMPLETED_ARCHIVE_DARK
    } else {
        COLOR_COMPLETED_ARCHIVE
    }
}

/// Curated accent colors for perspectives pinned to the left narrow colored icon rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PinnedAccentColor {
    /// Refined teal (default for built-in「今天可做」).
    Teal,
    /// Bright cyan-blue (`#0BA5EC` / `#38BDF8`).
    Cyan,
    /// Warm amber (`#D97706` / `#FBBF24`).
    Amber,
    /// Fresh emerald (`#10B981` / `#34D399`).
    Emerald,
    /// Vivid rose-purple (`#C026D3` / `#E879F9`).
    RosePurple,
    /// Crisp indigo (`#6366F1` / `#818CF8`).
    Indigo,
    /// Energetic coral (`#F43F5E` / `#FB7185`).
    Coral,
    /// Explicit user-configured 24-bit RGB hex value (e.g. `0x0EA5E9`).
    CustomHex(u32),
}

impl PinnedAccentColor {
    /// Curated named accents used for stable title-based color derivation on custom perspectives.
    pub const DERIVED_PALETTE: [Self; 6] = [
        Self::Cyan,
        Self::Amber,
        Self::Emerald,
        Self::RosePurple,
        Self::Indigo,
        Self::Coral,
    ];

    /// Resolves this accent into a concrete CPUI [`Color`] adapted for Light or Dark mode.
    pub const fn resolve(self, dark: bool) -> Color {
        match self {
            Self::Teal => built_in_today_accent(dark),
            Self::Cyan => perspective_accent(dark),
            Self::Amber => {
                if dark {
                    Color::hex(0xFBBF24)
                } else {
                    Color::hex(0xD97706)
                }
            }
            Self::Emerald => completed_archive_accent(dark),
            Self::RosePurple => {
                if dark {
                    Color::hex(0xE879F9)
                } else {
                    Color::hex(0xC026D3)
                }
            }
            Self::Indigo => {
                if dark {
                    Color::hex(0x818CF8)
                } else {
                    Color::hex(0x6366F1)
                }
            }
            Self::Coral => {
                if dark {
                    Color::hex(0xFB7185)
                } else {
                    Color::hex(0xF43F5E)
                }
            }
            Self::CustomHex(rgb) => Color::hex(rgb & 0x00FF_FFFF),
        }
    }

    /// Simplified Chinese display name for this accent preset.
    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::Teal => "青翠",
            Self::Cyan => "青蓝",
            Self::Amber => "琥珀",
            Self::Emerald => "翠绿",
            Self::RosePurple => "玫瑰紫",
            Self::Indigo => "靛蓝",
            Self::Coral => "珊瑚红",
            Self::CustomHex(_) => "自定义色",
        }
    }

    /// Serializes this accent to a compact wire token for SQLite `settings` persistence.
    pub fn to_wire_string(self) -> String {
        match self {
            Self::Teal => "teal".to_string(),
            Self::Cyan => "cyan".to_string(),
            Self::Amber => "amber".to_string(),
            Self::Emerald => "emerald".to_string(),
            Self::RosePurple => "rose_purple".to_string(),
            Self::Indigo => "indigo".to_string(),
            Self::Coral => "coral".to_string(),
            Self::CustomHex(rgb) => format!("#{:06X}", rgb & 0x00FF_FFFF),
        }
    }

    /// Parses a wire token produced by [`Self::to_wire_string`].
    pub fn from_wire_str(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if let Some(hex) = trimmed.strip_prefix('#') {
            if hex.len() == 6 {
                return u32::from_str_radix(hex, 16).ok().map(Self::CustomHex);
            }
            return None;
        }
        match trimmed.to_ascii_lowercase().as_str() {
            "teal" => Some(Self::Teal),
            "cyan" => Some(Self::Cyan),
            "amber" => Some(Self::Amber),
            "emerald" => Some(Self::Emerald),
            "rose_purple" | "rose" | "purple" => Some(Self::RosePurple),
            "indigo" => Some(Self::Indigo),
            "coral" => Some(Self::Coral),
            _ => None,
        }
    }
}

/// Stable 64-bit FNV-1a hash (platform- and compiler-version-independent) used to derive a
/// deterministic accent color from a custom perspective's title.
const fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
        i += 1;
    }
    hash
}

/// Derives a stable, refined theme accent color for a pinned perspective.
///
/// - [`PinnedPerspectiveId::BuiltInToday`] always uses the signature teal accent.
/// - [`PinnedPerspectiveId::Custom`] maps `title.trim()` deterministically into
///   [`PinnedAccentColor::DERIVED_PALETTE`] (falling back to [`PinnedAccentColor::Cyan`] when empty).
pub fn derive_perspective_accent(id: PinnedPerspectiveId, title: &str, dark: bool) -> Color {
    match id {
        PinnedPerspectiveId::BuiltInToday => PinnedAccentColor::Teal.resolve(dark),
        PinnedPerspectiveId::Custom(_) => {
            let trimmed = title.trim();
            if trimmed.is_empty() {
                return PinnedAccentColor::Cyan.resolve(dark);
            }
            let idx =
                (fnv1a_64(trimmed.as_bytes()) as usize) % PinnedAccentColor::DERIVED_PALETTE.len();
            PinnedAccentColor::DERIVED_PALETTE[idx].resolve(dark)
        }
    }
}

// ===========================================================================
// 2. Pinned Perspectives State & Persistence
// ===========================================================================

/// Identifier for a perspective that can be star-pinned to the left narrow colored icon rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PinnedPerspectiveId {
    /// Built-in「今天可做」perspective (`PerspectiveSpec::doable_today()`).
    BuiltInToday,
    /// User-defined custom perspective identified by its database UUID.
    Custom(Uuid),
}

impl PinnedPerspectiveId {
    /// Returns `true` when this ID refers to the built-in「今天可做」perspective.
    pub const fn is_built_in(self) -> bool {
        matches!(self, Self::BuiltInToday)
    }

    /// Returns the custom perspective UUID when [`Self::Custom`].
    pub const fn custom_id(self) -> Option<Uuid> {
        match self {
            Self::BuiltInToday => None,
            Self::Custom(id) => Some(id),
        }
    }

    /// Converts from [`PerspectiveSelection`].
    pub const fn from_perspective_selection(selection: PerspectiveSelection) -> Self {
        match selection {
            PerspectiveSelection::BuiltInTodayDoable => Self::BuiltInToday,
            PerspectiveSelection::Custom(id) => Self::Custom(id),
        }
    }

    /// Converts into [`PerspectiveSelection`].
    pub const fn to_perspective_selection(self) -> PerspectiveSelection {
        match self {
            Self::BuiltInToday => PerspectiveSelection::BuiltInTodayDoable,
            Self::Custom(id) => PerspectiveSelection::Custom(id),
        }
    }

    /// Serializes this identifier to a compact wire token (`"builtin:today"` or `"custom:<uuid>"`).
    pub fn to_wire_string(self) -> String {
        match self {
            Self::BuiltInToday => "builtin:today".to_string(),
            Self::Custom(id) => format!("custom:{id}"),
        }
    }

    /// Parses a wire token produced by [`Self::to_wire_string`] (also accepting a bare UUID).
    pub fn from_wire_str(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("builtin:today")
            || trimmed.eq_ignore_ascii_case("today")
            || trimmed.eq_ignore_ascii_case("doable_today")
        {
            return Some(Self::BuiltInToday);
        }
        let uuid_str = trimmed
            .strip_prefix("custom:")
            .or_else(|| trimmed.strip_prefix("CUSTOM:"))
            .unwrap_or(trimmed);
        Uuid::parse_str(uuid_str).ok().map(Self::Custom)
    }
}

/// One ordered entry in [`PinnedRailState`], pairing a [`PinnedPerspectiveId`] with an optional
/// custom rail accent override.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedRailEntry {
    pub id: PinnedPerspectiveId,
    pub custom_accent: Option<PinnedAccentColor>,
}

/// Ordered, deduplicated state of perspectives star-pinned to the left narrow colored icon rail.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PinnedRailState {
    entries: Vec<PinnedRailEntry>,
}

impl PinnedRailState {
    /// Creates an empty [`PinnedRailState`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns all pinned entries in rail display order.
    pub fn entries(&self) -> &[PinnedRailEntry] {
        &self.entries
    }

    /// Returns the ordered list of pinned [`PinnedPerspectiveId`]s.
    pub fn ids(&self) -> Vec<PinnedPerspectiveId> {
        self.entries.iter().map(|entry| entry.id).collect()
    }

    /// Number of currently pinned perspectives.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no perspectives are pinned.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns `true` when `id` is currently pinned to the left rail.
    pub fn is_pinned(&self, id: PinnedPerspectiveId) -> bool {
        self.entries.iter().any(|entry| entry.id == id)
    }

    /// Returns the zero-based position of `id` on the pinned rail, if pinned.
    pub fn position(&self, id: PinnedPerspectiveId) -> Option<usize> {
        self.entries.iter().position(|entry| entry.id == id)
    }

    /// Returns the optional custom accent override configured for `id`.
    pub fn custom_accent(&self, id: PinnedPerspectiveId) -> Option<PinnedAccentColor> {
        self.entries
            .iter()
            .find(|entry| entry.id == id)
            .and_then(|entry| entry.custom_accent)
    }

    /// Pins `id` to the end of the rail if not already pinned.
    ///
    /// Returns `true` if `id` was newly added, or `false` if it was already pinned.
    pub fn pin(&mut self, id: PinnedPerspectiveId) -> bool {
        self.pin_with_accent(id, None)
    }

    /// Pins `id` with an optional custom accent override.
    ///
    /// If `id` is already pinned and `accent.is_some()`, updates its custom accent in place and
    /// returns `false` (no new pin added).
    pub fn pin_with_accent(
        &mut self,
        id: PinnedPerspectiveId,
        accent: Option<PinnedAccentColor>,
    ) -> bool {
        if let Some(existing) = self.entries.iter_mut().find(|entry| entry.id == id) {
            if accent.is_some() {
                existing.custom_accent = accent;
            }
            return false;
        }
        self.entries.push(PinnedRailEntry {
            id,
            custom_accent: accent,
        });
        true
    }

    /// Updates or clears the custom accent override for an already-pinned perspective.
    ///
    /// Returns `true` if `id` was found and updated.
    pub fn set_custom_accent(
        &mut self,
        id: PinnedPerspectiveId,
        accent: Option<PinnedAccentColor>,
    ) -> bool {
        let Some(existing) = self.entries.iter_mut().find(|entry| entry.id == id) else {
            return false;
        };
        if existing.custom_accent == accent {
            return false;
        }
        existing.custom_accent = accent;
        true
    }

    /// Removes `id` from the pinned rail, preserving the relative order of all other entries.
    ///
    /// Returns `true` if `id` was present and removed.
    pub fn unpin(&mut self, id: PinnedPerspectiveId) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.id != id);
        self.entries.len() != before
    }

    /// Toggles the pinned state of `id`, returning `true` if `id` is now pinned or `false` if it
    /// was unpinned.
    pub fn toggle_pin(&mut self, id: PinnedPerspectiveId) -> bool {
        if self.is_pinned(id) {
            self.unpin(id);
            false
        } else {
            self.pin(id);
            true
        }
    }

    /// Moves pinned perspective `id` to `target_index` (clamped to `0..self.len()`).
    ///
    /// Returns `true` if `id` moved to a new index.
    pub fn reorder_pinned(&mut self, id: PinnedPerspectiveId, target_index: usize) -> bool {
        let Some(current_idx) = self.position(id) else {
            return false;
        };
        let clamped_target = target_index.min(self.entries.len().saturating_sub(1));
        if current_idx == clamped_target {
            return false;
        }
        let entry = self.entries.remove(current_idx);
        self.entries.insert(clamped_target, entry);
        true
    }

    /// Removes any pinned [`PinnedPerspectiveId::Custom`] entries whose UUID is no longer present
    /// in `valid_custom_ids`, while always preserving [`PinnedPerspectiveId::BuiltInToday`].
    ///
    /// Returns the number of pruned entries.
    pub fn prune_deleted(&mut self, valid_custom_ids: &HashSet<Uuid>) -> usize {
        let before = self.entries.len();
        self.entries.retain(|entry| match entry.id {
            PinnedPerspectiveId::BuiltInToday => true,
            PinnedPerspectiveId::Custom(id) => valid_custom_ids.contains(&id),
        });
        before.saturating_sub(self.entries.len())
    }

    /// Resolves the pinned perspective assigned to zero-based keyboard shortcut slot `slot_index`.
    ///
    /// Slot `0` maps to `Ctrl+8` (1st pinned perspective), slot `1` maps to `Ctrl+9` (2nd pinned
    /// perspective), etc.
    pub fn pinned_at_shortcut_slot(&self, slot_index: usize) -> Option<PinnedPerspectiveId> {
        self.entries.get(slot_index).map(|entry| entry.id)
    }

    /// Returns the conventional desktop shortcut hint (`"Ctrl+8"` / `"Ctrl+9"`) when `id` occupies
    /// one of the first two pinned rail slots.
    pub fn shortcut_hint_for(&self, id: PinnedPerspectiveId) -> Option<&'static str> {
        match self.position(id) {
            Some(0) => Some("Ctrl+8"),
            Some(1) => Some("Ctrl+9"),
            _ => None,
        }
    }

    /// Serializes this state into a deterministic, human-readable wire string suitable for SQLite
    /// `settings` storage (`"builtin:today;custom:<uuid>@amber"`).
    pub fn to_persisted_string(&self) -> String {
        self.entries
            .iter()
            .map(|entry| match entry.custom_accent {
                Some(accent) => {
                    format!("{}@{}", entry.id.to_wire_string(), accent.to_wire_string())
                }
                None => entry.id.to_wire_string(),
            })
            .collect::<Vec<_>>()
            .join(";")
    }

    /// Lossily parses a persisted wire string from SQLite `settings`, preserving order while
    /// deduplicating IDs and ignoring malformed entries.
    pub fn from_persisted_lossy(raw: &str) -> Self {
        let mut out = Self::new();
        for token in raw.split([';', ',', '\n']) {
            let trimmed = token.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (id_part, accent_part) = match trimmed.split_once('@') {
                Some((left, right)) => (left, Some(right)),
                None => (trimmed, None),
            };
            let Some(id) = PinnedPerspectiveId::from_wire_str(id_part) else {
                continue;
            };
            if out.is_pinned(id) {
                continue;
            }
            let custom_accent = accent_part.and_then(PinnedAccentColor::from_wire_str);
            out.entries.push(PinnedRailEntry { id, custom_accent });
        }
        out
    }

    /// Loads pinned perspectives from SQLite `settings` under [`SETTING_PINNED_PERSPECTIVES`].
    pub fn load_from_storage(storage: &Storage) -> CoreResult<Self> {
        match storage.get_setting_string(SETTING_PINNED_PERSPECTIVES)? {
            Some(raw) => Ok(Self::from_persisted_lossy(&raw)),
            None => Ok(Self::new()),
        }
    }

    /// Persists pinned perspectives to SQLite `settings` under [`SETTING_PINNED_PERSPECTIVES`].
    pub fn save_to_storage(&self, storage: &mut Storage) -> CoreResult<()> {
        let wire = self.to_persisted_string();
        storage.set_setting_string(SETTING_PINNED_PERSPECTIVES, &wire)
    }

    /// Builds render-ready [`PinnedRailItemView`]s in pinned order from live workspace perspective
    /// metadata (omitting any deleted custom perspectives not found in `custom_perspectives`).
    pub fn resolve_item_views(
        &self,
        built_in_today_count: usize,
        custom_perspectives: &[PerspectiveOutlineItem],
    ) -> Vec<PinnedRailItemView> {
        let by_id: HashMap<Uuid, &PerspectiveOutlineItem> = custom_perspectives
            .iter()
            .map(|item| (item.id, item))
            .collect();
        let mut views = Vec::with_capacity(self.entries.len());
        for (slot_idx, entry) in self.entries.iter().enumerate() {
            let shortcut_label = match slot_idx {
                0 => Some("Ctrl+8".to_string()),
                1 => Some("Ctrl+9".to_string()),
                _ => None,
            };
            match entry.id {
                PinnedPerspectiveId::BuiltInToday => {
                    views.push(PinnedRailItemView {
                        id: PinnedPerspectiveId::BuiltInToday,
                        title: DOABLE_TODAY_TITLE.to_string(),
                        icon: None,
                        matched_count: built_in_today_count,
                        custom_accent: entry.custom_accent,
                        shortcut_label,
                    });
                }
                PinnedPerspectiveId::Custom(id) => {
                    let Some(meta) = by_id.get(&id) else {
                        continue;
                    };
                    views.push(PinnedRailItemView {
                        id: PinnedPerspectiveId::Custom(id),
                        title: meta.title.clone(),
                        icon: meta.icon.clone(),
                        matched_count: meta.matched_count,
                        custom_accent: entry.custom_accent,
                        shortcut_label,
                    });
                }
            }
        }
        views
    }
}

// ===========================================================================
// 3. Left Narrow Icon Rail Extension Rendering & Perspective Pin Star Button
// ===========================================================================

/// Render model for a single pinned perspective tile on the left narrow colored icon rail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedRailItemView {
    pub id: PinnedPerspectiveId,
    pub title: String,
    pub icon: Option<String>,
    pub matched_count: usize,
    pub custom_accent: Option<PinnedAccentColor>,
    /// Optional shortcut badge text shown in hover tooltip (e.g. `"Ctrl+8"` / `"Ctrl+9"`).
    pub shortcut_label: Option<String>,
}

impl PinnedRailItemView {
    /// Resolves the icon & indicator accent color for this pinned rail tile.
    pub fn resolved_accent(&self, dark: bool) -> Color {
        match self.custom_accent {
            Some(accent) => accent.resolve(dark),
            None => derive_perspective_accent(self.id, &self.title, dark),
        }
    }
}

/// Typed user interactions emitted by the left icon rail extension section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RailExtensionAction {
    /// Left-clicked (or Space/Enter activated) a pinned perspective tile on the rail.
    SelectPinnedPerspective(PinnedPerspectiveId),
    /// Right-clicked a pinned perspective tile to unpin it from the rail.
    UnpinPerspective(PinnedPerspectiveId),
    /// Clicked the bottom emerald「已完成」archive entry tile.
    OpenCompletedArchive,
}

/// Truncates a perspective title cleanly to a compact micro-label that fits inside the 72px icon
/// rail without overflowing horizontally, safely respecting UTF-8 grapheme/character boundaries.
pub fn truncate_rail_label(title: &str, max_units: usize) -> String {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return "透视".to_string();
    }
    let total_units: usize = trimmed.chars().map(rail_char_width_units).sum();
    if total_units <= max_units {
        return trimmed.to_string();
    }
    let budget = max_units.saturating_sub(1);
    let mut used = 0usize;
    let mut out = String::new();
    for ch in trimmed.chars() {
        let w = rail_char_width_units(ch);
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    if out.is_empty()
        && let Some(first) = trimmed.chars().next()
    {
        out.push(first);
    }
    out.push('…');
    out
}

const fn rail_char_width_units(ch: char) -> usize {
    if ch.is_ascii() { 1 } else { 2 }
}

/// Detects a direct secondary (right) click on `response` without requiring a [`ContextMenuState`].
fn detect_secondary_click_point(
    ui: &Ui<'_>,
    response: &Response,
    context_menu: Option<&ContextMenuState>,
    drag_active: bool,
) -> Option<Point> {
    if let Some(cm) = context_menu {
        return context_menu_trigger_point(ui, response, cm, drag_active);
    }
    if drag_active {
        return None;
    }
    let input = ui.input();
    if !input.secondary || input.cancel {
        return None;
    }
    let (px, py) = input.pointer?;
    let rect = response.rect();
    if rect.w <= 0.0 || rect.h <= 0.0 {
        return None;
    }
    if response.secondary_clicked() || (response.hovered() && rect.contains(px, py)) {
        Some(Point::new(px, py))
    } else {
        None
    }
}

/// Renders all star-pinned perspective tiles for the left narrow colored icon rail.
///
/// Each tile shows:
/// - A refined colored icon (calendar-check badge for built-in「今天可做」, or tinted geometric
///   star / custom glyph squircle for user perspectives);
/// - A compact truncated bottom micro-label;
/// - A top-right overlapping capsule count bubble whenever `matched_count > 0` (`99+` cap);
/// - The signature OmniFocus active right-edge vertical indicator bar when `active_pinned == Some(item.id)`;
/// - Left-click activation (`SelectPinnedPerspective`) and right-click unpin (`UnpinPerspective`).
pub fn render_pinned_rail_items(
    ui: &mut Ui<'_>,
    palette: &Palette,
    items: &[PinnedRailItemView],
    active_pinned: Option<PinnedPerspectiveId>,
    drag_active: bool,
) -> Vec<RailExtensionAction> {
    let mut actions = Vec::new();
    for item in items {
        let selected = active_pinned == Some(item.id);
        let accent = item.resolved_accent(palette.is_dark);
        let short_label = truncate_rail_label(&item.title, 8);
        let count_text = if item.matched_count > 99 {
            "99+".to_string()
        } else {
            item.matched_count.to_string()
        };
        let tooltip = match item.shortcut_label.as_deref() {
            Some(shortcut) => format!("{} ({shortcut}) · 右键取消固定", item.title),
            None => format!("{} · 右键取消固定", item.title),
        };
        let aria_label = format!("固定透视：{}", item.title);
        let custom_glyph = item
            .icon
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let is_built_in = item.id.is_built_in();

        let resp = ui.key(("rail_pinned_item", item.id), |ui| {
            let resp = focusable_button_canvas(
                ui,
                ICON_RAIL_WIDTH,
                RAIL_ITEM_HEIGHT,
                &[Key::Space, Key::Enter],
            )
            .aria_role(Role::Link)
            .aria_label(&aria_label)
            .aria_value(&count_text)
            .rounded(8)
            .paint(|p| {
                let hovered = p.response().hovered();
                let pressed = p.response().pressed();

                if selected {
                    p.rounded(
                        Rect::new(6.0, 3.0, ICON_RAIL_WIDTH - 14.0, RAIL_ITEM_HEIGHT - 6.0),
                        8.0,
                        palette.rail_active_bg,
                    );
                    // Signature OmniFocus right-edge vertical indicator bar.
                    p.rounded(
                        Rect::new(ICON_RAIL_WIDTH - 4.5, 9.0, 3.5, RAIL_ITEM_HEIGHT - 18.0),
                        1.75,
                        accent,
                    );
                } else if pressed {
                    p.rounded(
                        Rect::new(6.0, 3.0, ICON_RAIL_WIDTH - 14.0, RAIL_ITEM_HEIGHT - 6.0),
                        8.0,
                        palette.rail_active_bg,
                    );
                } else if hovered {
                    p.rounded(
                        Rect::new(6.0, 3.0, ICON_RAIL_WIDTH - 14.0, RAIL_ITEM_HEIGHT - 6.0),
                        8.0,
                        palette.rail_hover,
                    );
                }

                // Refined icon center area
                let icon_size = 22.0;
                let icon_x = ((ICON_RAIL_WIDTH - icon_size) / 2.0).round();
                let icon_y = 10.0;

                if is_built_in {
                    p.icon(
                        IconName::CalendarCheck,
                        Rect::new(icon_x, icon_y, icon_size, icon_size),
                        accent,
                    );
                } else {
                    let badge_size = 24.0;
                    let bx = ((ICON_RAIL_WIDTH - badge_size) / 2.0).round();
                    let by = 9.0;
                    p.rounded(
                        Rect::new(bx, by, badge_size, badge_size),
                        7.0,
                        accent.alpha(if palette.is_dark { 0.22 } else { 0.14 }),
                    );
                    if let Some(glyph) = custom_glyph {
                        let glyph_font = Font::ui(13.0).weight(FontWeight::SEMIBOLD);
                        let gw = p.measure(glyph_font, glyph);
                        let gx = bx + (badge_size - gw) / 2.0;
                        p.text(glyph_font, (gx, by + 4.5), glyph, accent);
                    } else {
                        // Crisp geometric 4-point compass star + center core.
                        let cx = bx + badge_size / 2.0;
                        let cy = by + badge_size / 2.0;
                        p.line((cx, cy - 6.5), (cx, cy + 6.5), 1.7, accent);
                        p.line((cx - 6.5, cy), (cx + 6.5, cy), 1.7, accent);
                        p.line((cx - 4.2, cy - 4.2), (cx + 4.2, cy + 4.2), 1.3, accent);
                        p.line((cx - 4.2, cy + 4.2), (cx + 4.2, cy - 4.2), 1.3, accent);
                        p.rounded(Rect::new(cx - 2.4, cy - 2.4, 4.8, 4.8), 2.4, accent);
                    }
                }

                // Top-right overlapping capsule count bubble whenever count > 0.
                if item.matched_count > 0 {
                    let badge_font = Font::ui(10.0).bold();
                    let num_w = p.measure(badge_font, &count_text);
                    let pill_h = 16.0;
                    let pill_w = (num_w + 9.0).max(pill_h);
                    let pill_x = (icon_x + 14.0).min(ICON_RAIL_WIDTH - pill_w - 7.0);
                    let pill_y = 4.0;

                    let halo = if selected {
                        palette.rail_active_bg
                    } else {
                        palette.rail_bg
                    };
                    p.rounded(
                        Rect::new(pill_x - 1.5, pill_y - 1.5, pill_w + 3.0, pill_h + 3.0),
                        (pill_h + 3.0) / 2.0,
                        halo,
                    );
                    let pill_color = if selected {
                        accent.mix(palette.rail_badge_bg, 0.35)
                    } else {
                        palette.rail_badge_bg
                    };
                    p.rounded(
                        Rect::new(pill_x, pill_y, pill_w, pill_h),
                        pill_h / 2.0,
                        pill_color,
                    );
                    let tx = pill_x + (pill_w - num_w) / 2.0;
                    p.text(
                        badge_font,
                        (tx, pill_y + 2.8),
                        &count_text,
                        palette.rail_badge_fg,
                    );
                }

                // Centered compact micro-label
                let label_font = if selected {
                    Font::ui(11.0).weight(FontWeight::SEMIBOLD)
                } else {
                    Font::ui(11.0)
                };
                let label_color = if selected {
                    palette.rail_label_active
                } else {
                    palette.rail_label
                };
                let label_w = p.measure(label_font, &short_label);
                let label_x = ((ICON_RAIL_WIDTH - label_w) / 2.0).max(2.0);
                p.text(label_font, (label_x, 38.0), &short_label, label_color);
            });

            if resp.hovered() {
                ui.set_cursor(CursorIcon::Pointer);
            }
            ui.tooltip(&resp, &tooltip);
            resp
        });

        if detect_secondary_click_point(ui, &resp, None, drag_active).is_some() {
            actions.push(RailExtensionAction::UnpinPerspective(item.id));
        } else if !drag_active && canvas_activated(ui, &resp, false) {
            actions.push(RailExtensionAction::SelectPinnedPerspective(item.id));
        }
    }
    actions
}

/// Renders the dedicated bottom「已完成」Completed Archive entry tile on the left narrow icon rail.
///
/// Features an emerald-green check-archive badge icon, centered `"已完成"` micro-label, optional
/// top-right count capsule (e.g. today's completed count when `badge_count > 0`), and active
/// right-edge emerald vertical bar.
pub fn render_completed_archive_rail_item(
    ui: &mut Ui<'_>,
    palette: &Palette,
    badge_count: usize,
    selected: bool,
) -> (bool, Response) {
    let accent = completed_archive_accent(palette.is_dark);
    let label = "已完成";
    let count_text = if badge_count > 99 {
        "99+".to_string()
    } else {
        badge_count.to_string()
    };
    let tooltip = if badge_count > 0 {
        format!("已完成归档（今日已完成 {badge_count} 项）· 按完成时间倒序回顾")
    } else {
        "已完成归档 · 按完成时间倒序回顾历史战果".to_string()
    };

    let resp = ui.key("rail_completed_archive_entry", |ui| {
        let resp = focusable_button_canvas(
            ui,
            ICON_RAIL_WIDTH,
            RAIL_ITEM_HEIGHT,
            &[Key::Space, Key::Enter],
        )
        .aria_role(Role::Link)
        .aria_label("已完成")
        .aria_value(&count_text)
        .rounded(8)
        .paint(|p| {
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();

            if selected {
                p.rounded(
                    Rect::new(6.0, 3.0, ICON_RAIL_WIDTH - 14.0, RAIL_ITEM_HEIGHT - 6.0),
                    8.0,
                    palette.rail_active_bg,
                );
                p.rounded(
                    Rect::new(ICON_RAIL_WIDTH - 4.5, 9.0, 3.5, RAIL_ITEM_HEIGHT - 18.0),
                    1.75,
                    accent,
                );
            } else if pressed {
                p.rounded(
                    Rect::new(6.0, 3.0, ICON_RAIL_WIDTH - 14.0, RAIL_ITEM_HEIGHT - 6.0),
                    8.0,
                    palette.rail_active_bg,
                );
            } else if hovered {
                p.rounded(
                    Rect::new(6.0, 3.0, ICON_RAIL_WIDTH - 14.0, RAIL_ITEM_HEIGHT - 6.0),
                    8.0,
                    palette.rail_hover,
                );
            }

            // Emerald check-archive icon: crisp rounded archive box with solid emerald check disc.
            let icon_size = 22.0;
            let icon_x = ((ICON_RAIL_WIDTH - icon_size) / 2.0).round();
            let icon_y = 10.0;
            p.rounded(
                Rect::new(icon_x - 1.0, icon_y - 1.0, icon_size + 2.0, icon_size + 2.0),
                7.0,
                accent.alpha(if palette.is_dark { 0.22 } else { 0.14 }),
            );
            p.rounded(
                Rect::new(icon_x + 2.0, icon_y + 2.0, icon_size - 4.0, icon_size - 4.0),
                (icon_size - 4.0) / 2.0,
                accent,
            );
            p.icon(
                IconName::Check,
                Rect::new(icon_x + 5.5, icon_y + 5.5, 11.0, 11.0),
                Color::hex(0xFFFFFF),
            );

            if badge_count > 0 {
                let badge_font = Font::ui(10.0).bold();
                let num_w = p.measure(badge_font, &count_text);
                let pill_h = 16.0;
                let pill_w = (num_w + 9.0).max(pill_h);
                let pill_x = (icon_x + 14.0).min(ICON_RAIL_WIDTH - pill_w - 7.0);
                let pill_y = 4.0;

                let halo = if selected {
                    palette.rail_active_bg
                } else {
                    palette.rail_bg
                };
                p.rounded(
                    Rect::new(pill_x - 1.5, pill_y - 1.5, pill_w + 3.0, pill_h + 3.0),
                    (pill_h + 3.0) / 2.0,
                    halo,
                );
                let pill_color = if selected {
                    accent.mix(palette.rail_badge_bg, 0.25)
                } else {
                    accent
                };
                p.rounded(
                    Rect::new(pill_x, pill_y, pill_w, pill_h),
                    pill_h / 2.0,
                    pill_color,
                );
                let tx = pill_x + (pill_w - num_w) / 2.0;
                p.text(
                    badge_font,
                    (tx, pill_y + 2.8),
                    &count_text,
                    palette.rail_badge_fg,
                );
            }

            let label_font = if selected {
                Font::ui(11.0).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(11.0)
            };
            let label_color = if selected {
                palette.rail_label_active
            } else {
                palette.rail_label
            };
            let label_w = p.measure(label_font, label);
            let label_x = ((ICON_RAIL_WIDTH - label_w) / 2.0).max(2.0);
            p.text(label_font, (label_x, 38.0), label, label_color);
        });

        if resp.hovered() {
            ui.set_cursor(CursorIcon::Pointer);
        }
        ui.tooltip(&resp, &tooltip);
        resp
    });

    (canvas_activated(ui, &resp, false), resp)
}

/// Renders the complete left narrow icon rail extension section below the 7 built-in views:
///
/// 1. Subtle horizontal divider separating built-in views from pinned custom perspectives;
/// 2. User-pinned perspective tiles ([`render_pinned_rail_items`]);
/// 3. Flexible spacer pushing the bottom archive anchor down cleanly;
/// 4. Subtle divider + bottom emerald「已完成」Completed Archive entry tile
///    ([`render_completed_archive_rail_item`]).
#[allow(clippy::too_many_arguments)]
pub fn render_rail_extension_section(
    ui: &mut Ui<'_>,
    palette: &Palette,
    pinned_items: &[PinnedRailItemView],
    active_pinned: Option<PinnedPerspectiveId>,
    completed_archive_active: bool,
    today_completed_count: usize,
    drag_active: bool,
) -> Vec<RailExtensionAction> {
    let mut actions = Vec::new();

    ui.column()
        .w(ICON_RAIL_WIDTH)
        .h_fill()
        .items_center()
        .gap(4)
        .children(|ui| {
            if !pinned_items.is_empty() {
                ui.container(
                    Style::default()
                        .w(ICON_RAIL_WIDTH - 24.0)
                        .h(1)
                        .bg(palette.rail_divider),
                );
                actions.extend(render_pinned_rail_items(
                    ui,
                    palette,
                    pinned_items,
                    active_pinned,
                    drag_active,
                ));
            }

            ui.spacer();

            ui.container(
                Style::default()
                    .w(ICON_RAIL_WIDTH - 24.0)
                    .h(1)
                    .bg(palette.rail_divider),
            );
            let (archive_clicked, _) = render_completed_archive_rail_item(
                ui,
                palette,
                today_completed_count,
                completed_archive_active,
            );
            if !drag_active && archive_clicked {
                actions.push(RailExtensionAction::OpenCompletedArchive);
            }
        });

    actions
}

/// Compact star toggle button (`★` pinned / `☆` unpinned) designed to sit beside perspective
/// outline rows so users can pin or unpin any perspective onto the left colored icon rail in one
/// click.
pub fn render_perspective_pin_star_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    id: PinnedPerspectiveId,
    title: &str,
    pinned: bool,
) -> bool {
    const SIZE: f32 = 22.0;
    let star_accent = if palette.is_dark {
        COLOR_PIN_STAR_DARK
    } else {
        COLOR_PIN_STAR_LIGHT
    };
    let aria_label = format!("固定透视到图标轨：{title}");
    let aria_value = if pinned { "已固定" } else { "未固定" };
    let tooltip = if pinned {
        format!("「{title}」已固定到左侧图标轨 · 点击取消固定")
    } else {
        format!("将「{title}」固定到左侧彩色图标轨")
    };
    let glyph = if pinned { "★" } else { "☆" };

    ui.key(("perspective_pin_star", id), |ui| {
        let resp = focusable_button_canvas(ui, SIZE, SIZE, &[Key::Space, Key::Enter])
            .aria_role(Role::Button)
            .aria_label(&aria_label)
            .aria_value(aria_value)
            .rounded(5)
            .paint(|p| {
                let hovered = p.response().hovered();
                let pressed = p.response().pressed();
                let bg = if pressed {
                    Some(star_accent.alpha(if palette.is_dark { 0.28 } else { 0.20 }))
                } else if hovered {
                    Some(star_accent.alpha(if palette.is_dark { 0.18 } else { 0.13 }))
                } else if pinned {
                    Some(star_accent.alpha(if palette.is_dark { 0.12 } else { 0.08 }))
                } else {
                    None
                };
                if let Some(fill) = bg {
                    p.rounded(Rect::new(0.0, 0.0, SIZE, SIZE), 5.0, fill);
                }

                let color = if pinned || hovered || pressed {
                    star_accent
                } else {
                    palette.text_muted
                };
                let font = Font::ui(13.0).weight(if pinned {
                    FontWeight::BOLD
                } else {
                    FontWeight::NORMAL
                });
                let tw = p.measure(font, glyph);
                let tx = (SIZE - tw) / 2.0;
                p.text(font, (tx, 3.0), glyph, color);
            });

        if resp.hovered() {
            ui.set_cursor(CursorIcon::Pointer);
        }
        ui.tooltip(&resp, &tooltip);
        canvas_activated(ui, &resp, false)
    })
}

// ===========================================================================
// 4. Completed Archive Time Bucketing Engine & View Model (`F-55`)
// ===========================================================================

/// Inclusion scope for the independent「已完成」Completed Archive view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CompletedArchiveScope {
    /// Only completed tasks (`completed_at IS NOT NULL`, default).
    #[default]
    CompletedOnly,
    /// Both completed tasks and dropped tasks (`completed_at IS NOT NULL OR dropped_at IS NOT NULL`).
    CompletedAndDropped,
}

impl CompletedArchiveScope {
    /// All supported archive scopes in display order.
    pub const ALL: [Self; 2] = [Self::CompletedOnly, Self::CompletedAndDropped];

    /// Compact Simplified Chinese capsule label.
    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::CompletedOnly => "仅已完成",
            Self::CompletedAndDropped => "含已放弃",
        }
    }

    /// Returns whether a task with `status` belongs in this archive scope.
    pub const fn matches_status(self, status: TaskLifecycleStatus) -> bool {
        match self {
            Self::CompletedOnly => matches!(status, TaskLifecycleStatus::Completed),
            Self::CompletedAndDropped => {
                matches!(
                    status,
                    TaskLifecycleStatus::Completed | TaskLifecycleStatus::Dropped
                )
            }
        }
    }
}

/// Time-bucket key for reverse-chronological Completed Archive grouping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompletedBucketKey {
    /// Completed on `today` (or later in case of clock skew).
    Today,
    /// Completed on `today - 1 day`.
    Yesterday,
    /// Completed earlier in the current ISO week (Monday ..= `today - 2 days`).
    EarlierThisWeek,
    /// Completed earlier in the current calendar month (1st of month ..= last Sunday).
    EarlierThisMonth,
    /// Completed in a prior calendar month, ordered reverse-chronologically.
    YearMonth { year: i32, month: u32 },
}

impl CompletedBucketKey {
    /// Classifies local completion date `done_date` into its time bucket relative to `today`.
    ///
    /// Week boundaries follow ISO / Simplified Chinese Monday-first weeks (`Weekday::Mon`).
    pub fn classify(done_date: NaiveDate, today: NaiveDate) -> Self {
        if done_date >= today {
            return Self::Today;
        }
        let yesterday = today - TimeDelta::days(1);
        if done_date == yesterday {
            return Self::Yesterday;
        }
        let days_from_monday = today.weekday().num_days_from_monday() as i64;
        let week_start = today - TimeDelta::days(days_from_monday);
        if done_date >= week_start && done_date < yesterday {
            return Self::EarlierThisWeek;
        }
        let month_start = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap_or(today);
        if done_date >= month_start && done_date < week_start && done_date < yesterday {
            return Self::EarlierThisMonth;
        }
        Self::YearMonth {
            year: done_date.year(),
            month: done_date.month(),
        }
    }

    /// Deterministic globally unique identifier string for collapse state and CPUI keying.
    pub fn group_id(self) -> String {
        match self {
            Self::Today => "completed:today".to_string(),
            Self::Yesterday => "completed:yesterday".to_string(),
            Self::EarlierThisWeek => "completed:earlier_this_week".to_string(),
            Self::EarlierThisMonth => "completed:earlier_this_month".to_string(),
            Self::YearMonth { year, month } => format!("completed:ym:{year:04}-{month:02}"),
        }
    }

    /// Simplified Chinese heading shown on the collapsible group header.
    pub fn title_zh(self) -> String {
        match self {
            Self::Today => "今天".to_string(),
            Self::Yesterday => "昨天".to_string(),
            Self::EarlierThisWeek => "本周早些时候".to_string(),
            Self::EarlierThisMonth => "本月早些时候".to_string(),
            Self::YearMonth { year, month } => format!("{year:04} 年 {month:02} 月"),
        }
    }

    const fn rank(self) -> u8 {
        match self {
            Self::Today => 0,
            Self::Yesterday => 1,
            Self::EarlierThisWeek => 2,
            Self::EarlierThisMonth => 3,
            Self::YearMonth { .. } => 4,
        }
    }
}

impl Ord for CompletedBucketKey {
    fn cmp(&self, other: &Self) -> Ordering {
        self.rank()
            .cmp(&other.rank())
            .then_with(|| match (self, other) {
                (
                    Self::YearMonth {
                        year: ly,
                        month: lm,
                    },
                    Self::YearMonth {
                        year: ry,
                        month: rm,
                    },
                ) => ry.cmp(ly).then_with(|| rm.cmp(lm)),
                _ => Ordering::Equal,
            })
    }
}

impl PartialOrd for CompletedBucketKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Resolves the effective archive timestamp for a closed task:
/// `completed_at` first, then `dropped_at`, falling back to `modified_at`.
pub fn resolve_closed_timestamp(task: &Task) -> &UtcTimestamp {
    task.completed_at
        .as_ref()
        .or(task.dropped_at.as_ref())
        .unwrap_or(&task.modified_at)
}

/// Formats a task's local closed timestamp concisely for display on archive rows:
/// - Same day as `today`: `"14:32 完成"` (or `"14:32 放弃"`)
/// - Same calendar year: `"12-05 18:10"`
/// - Earlier calendar year: `"2025-12-31 23:45"`
pub fn format_archive_timestamp(
    closed_local: NaiveDateTime,
    today: NaiveDate,
    status: TaskLifecycleStatus,
) -> String {
    if closed_local.date() == today {
        let verb = match status {
            TaskLifecycleStatus::Dropped => "放弃",
            _ => "完成",
        };
        format!(
            "{:02}:{:02} {verb}",
            closed_local.hour(),
            closed_local.minute()
        )
    } else if closed_local.year() == today.year() {
        format!(
            "{:02}-{:02} {:02}:{:02}",
            closed_local.month(),
            closed_local.day(),
            closed_local.hour(),
            closed_local.minute()
        )
    } else {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            closed_local.year(),
            closed_local.month(),
            closed_local.day(),
            closed_local.hour(),
            closed_local.minute()
        )
    }
}

/// Single archived task row rendered inside a [`CompletedArchiveGroup`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedArchiveRow {
    pub task_id: Uuid,
    pub title: String,
    pub note: Option<String>,
    pub project_id: Option<Uuid>,
    pub project_path: Option<String>,
    pub tag_titles: Vec<String>,
    pub lifecycle_status: TaskLifecycleStatus,
    pub closed_at_utc: DateTime<Utc>,
    pub closed_at_local: NaiveDateTime,
    pub effective_flagged: bool,
    pub is_repeating: bool,
    pub is_action_group: bool,
}

impl CompletedArchiveRow {
    /// Builds a [`CompletedArchiveRow`] from a hydrated [`TaskItemView`] in timezone `tz`.
    pub fn from_task_item<Tz: TimeZone>(
        item: &TaskItemView,
        project_path: Option<String>,
        tz: &Tz,
    ) -> Self {
        let closed_at_utc = resolve_closed_timestamp(&item.task).to_datetime();
        let closed_at_local = closed_at_utc.with_timezone(tz).naive_local();
        let resolved_project = project_path.or_else(|| item.project_title.clone());
        Self {
            task_id: item.task.id,
            title: item.task.title.clone(),
            note: item.task.note.clone(),
            project_id: item.task.project_id,
            project_path: resolved_project,
            tag_titles: item.tags.iter().map(|t| t.title.clone()).collect(),
            lifecycle_status: item.task.lifecycle_status(),
            closed_at_utc,
            closed_at_local,
            effective_flagged: item.task.flagged || item.effective.inherited_flagged,
            is_repeating: item.task.repeat_rule.is_some(),
            is_action_group: item.subtask_count > 0,
        }
    }

    /// Builds the unified [`StatusCircleSpec`] for this archived task row.
    pub(crate) const fn status_circle_spec(&self) -> StatusCircleSpec {
        StatusCircleSpec::new(
            self.lifecycle_status,
            TaskUrgency::None,
            self.effective_flagged,
            self.is_repeating,
            self.is_action_group,
        )
    }

    fn matches_keyword(&self, query: &str) -> bool {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return true;
        }
        let mut fields: Vec<&str> = Vec::with_capacity(3 + self.tag_titles.len());
        fields.push(self.title.as_str());
        if let Some(note) = self.note.as_deref() {
            fields.push(note);
        }
        if let Some(project) = self.project_path.as_deref() {
            fields.push(project);
        }
        for tag in &self.tag_titles {
            fields.push(tag.as_str());
        }
        matches_search_tokens(trimmed, &fields)
    }
}

/// One non-empty time-bucket section in the Completed Archive view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedArchiveGroup {
    pub group_id: String,
    pub key: CompletedBucketKey,
    pub title: String,
    pub tasks: Vec<CompletedArchiveRow>,
}

/// Complete read-only snapshot rendered by [`render_completed_archive_stage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedArchiveSnapshot {
    pub today: NaiveDate,
    pub scope: CompletedArchiveScope,
    /// Number of tasks completed (`Completed`) on `today` across the workspace.
    pub today_completed_count: usize,
    /// Total archived tasks matching `scope` before keyword filtering.
    pub total_archived_count: usize,
    /// Number of archived tasks matching both `scope` and the active keyword filter.
    pub matched_count: usize,
    /// Reverse-chronological time-bucket groups.
    pub groups: Vec<CompletedArchiveGroup>,
}

/// Builds reverse-chronological [`CompletedArchiveGroup`]s from workspace `tasks` using the local
/// system timezone.
///
/// Only non-deleted tasks whose lifecycle status matches `scope` are included. Tasks within every
/// bucket are ordered by completion timestamp descending, and buckets are ordered:
/// `今天` -> `昨天` -> `本周早些时候` -> `本月早些时候` -> `YYYY 年 MM 月` (descending).
pub fn build_completed_archive_groups(
    tasks: &[TaskItemView],
    today: NaiveDate,
    scope: CompletedArchiveScope,
    filter_query: &str,
    project_paths: &HashMap<Uuid, String>,
) -> Vec<CompletedArchiveGroup> {
    build_completed_archive_snapshot_in_tz(tasks, today, scope, filter_query, project_paths, &Local)
        .groups
}

/// Timezone-injectable variant of [`build_completed_archive_groups`] returning full header summary
/// counts alongside the grouped archive rows (ideal for deterministic unit tests and host wiring).
pub fn build_completed_archive_snapshot_in_tz<Tz: TimeZone>(
    tasks: &[TaskItemView],
    today: NaiveDate,
    scope: CompletedArchiveScope,
    filter_query: &str,
    project_paths: &HashMap<Uuid, String>,
    tz: &Tz,
) -> CompletedArchiveSnapshot {
    let mut today_completed_count = 0usize;
    let mut total_archived_count = 0usize;
    let mut matched_count = 0usize;
    let mut buckets: BTreeMap<CompletedBucketKey, Vec<CompletedArchiveRow>> = BTreeMap::new();

    for item in tasks {
        if item.task.deleted_at.is_some() {
            continue;
        }
        let status = item.task.lifecycle_status();
        if !status.is_closed() {
            continue;
        }

        let project_path = item
            .task
            .project_id
            .and_then(|pid| project_paths.get(&pid).cloned());
        let row = CompletedArchiveRow::from_task_item(item, project_path, tz);

        if status == TaskLifecycleStatus::Completed && row.closed_at_local.date() >= today {
            today_completed_count += 1;
        }

        if !scope.matches_status(status) {
            continue;
        }
        total_archived_count += 1;

        if !row.matches_keyword(filter_query) {
            continue;
        }
        matched_count += 1;

        let bucket_key = CompletedBucketKey::classify(row.closed_at_local.date(), today);
        buckets.entry(bucket_key).or_default().push(row);
    }

    let mut groups = Vec::with_capacity(buckets.len());
    for (key, mut rows) in buckets {
        rows.sort_by(|a, b| {
            b.closed_at_utc
                .cmp(&a.closed_at_utc)
                .then_with(|| a.task_id.cmp(&b.task_id))
        });
        groups.push(CompletedArchiveGroup {
            group_id: key.group_id(),
            key,
            title: key.title_zh(),
            tasks: rows,
        });
    }

    CompletedArchiveSnapshot {
        today,
        scope,
        today_completed_count,
        total_archived_count,
        matched_count,
        groups,
    }
}

/// Convenience wrapper over [`build_completed_archive_snapshot_in_tz`] using the system [`Local`]
/// timezone.
pub fn build_completed_archive_snapshot(
    tasks: &[TaskItemView],
    today: NaiveDate,
    scope: CompletedArchiveScope,
    filter_query: &str,
    project_paths: &HashMap<Uuid, String>,
) -> CompletedArchiveSnapshot {
    build_completed_archive_snapshot_in_tz(tasks, today, scope, filter_query, project_paths, &Local)
}

// ===========================================================================
// 5. Completed Archive State, Actions & O(log G) Virtualized List
// ===========================================================================

/// Deferred user actions emitted by [`render_completed_archive_stage`].
#[derive(Debug, Clone, PartialEq)]
pub enum CompletedArchiveAction {
    /// Clicking a closed task's status circle reopens (reactivates) it through the host Undo stack.
    ReopenTask(Uuid),
    /// Clicking an archived task row selects it (syncing the right-hand inspector).
    SelectTask(Uuid),
    /// Right-clicking an archived task row opens the desktop context menu at `point`.
    OpenContextMenu { task_id: Uuid, point: Point },
    /// Toggled the archive scope capsule (`仅已完成` vs `含已放弃`).
    ScopeChanged(CompletedArchiveScope),
    /// Updated the in-view keyword filter text.
    FilterQueryChanged(String),
    /// Toggled collapse state of a time-bucket header.
    ToggleGroupCollapsed(String),
    /// Expanded all time-bucket groups.
    ExpandAllGroups,
    /// Collapsed all time-bucket groups.
    CollapseAllGroups,
}

/// Upgraded deferred action set emitted by [`render_completed_archive_stage_with_options`]
/// (`OPT-23` / `OPT-24`), adding `ClickModifiers` pass-through for multi-selection, inline note
/// expand/collapse, and clickable `🔗` URL launches.
#[derive(Debug, Clone, PartialEq)]
pub enum CompletedArchiveStageAction {
    /// Clicking a closed task's status circle reopens (reactivates) it through the host Undo stack.
    ReopenTask(Uuid),
    /// Clicking an archived task row selects it with desktop modifier keys (`Ctrl/Cmd`, `Shift`).
    SelectTask {
        task_id: Uuid,
        modifiers: ClickModifiers,
    },
    /// Right-clicking an archived task row opens the desktop context menu at `point`.
    OpenContextMenu { task_id: Uuid, point: Point },
    /// Toggled the archive scope capsule (`仅已完成` vs `含已放弃`).
    ScopeChanged(CompletedArchiveScope),
    /// Updated the in-view keyword filter text.
    FilterQueryChanged(String),
    /// Toggled collapse state of a time-bucket header.
    ToggleGroupCollapsed(String),
    /// Expanded all time-bucket groups.
    ExpandAllGroups,
    /// Collapsed all time-bucket groups.
    CollapseAllGroups,
    /// Clicked the row's note indicator icon or expanded card's「收起」button (`OPT-08` / `OPT-24`).
    ToggleNoteExpanded(Uuid),
    /// Clicked the expanded note card's「编辑」button (`OPT-24`).
    EditTaskNote(Uuid),
    /// Clicked a validated `http://` / `https://` hyperlink capsule inside a task's note (`OPT-08`).
    OpenNoteUrl { task_id: Uuid, url: String },
}

impl CompletedArchiveStageAction {
    /// Projects this upgraded action into a legacy [`CompletedArchiveAction`] when representable.
    pub fn into_legacy(self) -> Option<CompletedArchiveAction> {
        match self {
            Self::ReopenTask(id) => Some(CompletedArchiveAction::ReopenTask(id)),
            Self::SelectTask { task_id, .. } => Some(CompletedArchiveAction::SelectTask(task_id)),
            Self::OpenContextMenu { task_id, point } => {
                Some(CompletedArchiveAction::OpenContextMenu { task_id, point })
            }
            Self::ScopeChanged(scope) => Some(CompletedArchiveAction::ScopeChanged(scope)),
            Self::FilterQueryChanged(q) => Some(CompletedArchiveAction::FilterQueryChanged(q)),
            Self::ToggleGroupCollapsed(g) => Some(CompletedArchiveAction::ToggleGroupCollapsed(g)),
            Self::ExpandAllGroups => Some(CompletedArchiveAction::ExpandAllGroups),
            Self::CollapseAllGroups => Some(CompletedArchiveAction::CollapseAllGroups),
            Self::ToggleNoteExpanded(_) | Self::EditTaskNote(_) | Self::OpenNoteUrl { .. } => None,
        }
    }
}

/// Returns all currently visible (non-collapsed) archived task IDs in exact display order,
/// suitable for passing as `visible_order` into [`crate::multi_select::MultiSelectState`]
/// (`Shift+Click` range selection and `Ctrl+A` select-all) (`OPT-23`).
pub fn visible_archive_task_ids(
    snapshot: &CompletedArchiveSnapshot,
    state: &CompletedArchiveState,
) -> Vec<Uuid> {
    let mut ids = Vec::with_capacity(snapshot.matched_count);
    for group in &snapshot.groups {
        if state.is_group_collapsed(&group.group_id) {
            continue;
        }
        for row in &group.tasks {
            ids.push(row.task_id);
        }
    }
    ids
}

/// Transient UI state for the independent「已完成」Completed Archive stage: scope toggle,
/// in-view keyword filter, collapsed time buckets, and viewport virtualization telemetry.
#[derive(Debug, Clone)]
pub struct CompletedArchiveState {
    pub scope: CompletedArchiveScope,
    pub filter_query: String,
    collapsed_groups: HashSet<String>,
    viewport_rect: Rect,
    content_rect: Rect,
    last_scroll_y: f32,
    scroll_epoch: u64,
    header_slot_h: f32,
    unselected_row_h: f32,
    selected_row_h: f32,
    last_rendered_range: Range<usize>,
    last_total_rows: usize,
}

impl Default for CompletedArchiveState {
    fn default() -> Self {
        Self {
            scope: CompletedArchiveScope::CompletedOnly,
            filter_query: String::new(),
            collapsed_groups: HashSet::new(),
            viewport_rect: Rect::default(),
            content_rect: Rect::default(),
            last_scroll_y: 0.0,
            scroll_epoch: 0,
            header_slot_h: ARCHIVE_DEFAULT_HEADER_H,
            unselected_row_h: ARCHIVE_DEFAULT_UNSELECTED_ROW_H,
            selected_row_h: ARCHIVE_DEFAULT_SELECTED_ROW_H,
            last_rendered_range: 0..0,
            last_total_rows: 0,
        }
    }
}

impl CompletedArchiveState {
    /// Creates a default [`CompletedArchiveState`] (`CompletedOnly`, empty filter, all expanded).
    pub fn new() -> Self {
        Self::default()
    }

    /// Resets cached scroll geometry and advances the scroll container key to scroll back to top.
    pub fn reset_scroll(&mut self) {
        self.content_rect = Rect::default();
        self.last_scroll_y = 0.0;
        self.scroll_epoch = self.scroll_epoch.wrapping_add(1);
    }

    /// Returns `true` when `group_id` is currently collapsed.
    pub fn is_group_collapsed(&self, group_id: &str) -> bool {
        self.collapsed_groups.contains(group_id)
    }

    /// Toggles collapse state for `group_id` and returns the new state (`true` = collapsed).
    pub fn toggle_group_collapsed(&mut self, group_id: &str) -> bool {
        if self.collapsed_groups.remove(group_id) {
            false
        } else {
            self.collapsed_groups.insert(group_id.to_string());
            true
        }
    }

    /// Expands all collapsed time-bucket groups.
    pub fn expand_all_groups(&mut self) {
        self.collapsed_groups.clear();
    }

    /// Collapses every group ID yielded by `group_ids`.
    pub fn collapse_all_groups(&mut self, group_ids: impl IntoIterator<Item = String>) {
        self.collapsed_groups.extend(group_ids);
    }

    /// Returns a read-only view of collapsed group IDs.
    pub fn collapsed_groups(&self) -> &HashSet<String> {
        &self.collapsed_groups
    }

    /// Number of virtual rows materialized on the most recent frame.
    pub const fn last_rendered_rows(&self) -> usize {
        self.last_rendered_range
            .end
            .saturating_sub(self.last_rendered_range.start)
    }

    /// Flattened virtual row range materialized on the most recent frame.
    pub fn last_rendered_range(&self) -> Range<usize> {
        self.last_rendered_range.clone()
    }

    /// Total flattened virtual rows (headers + expanded task rows) on the most recent frame.
    pub const fn last_total_rows(&self) -> usize {
        self.last_total_rows
    }

    /// Most recently measured scroll viewport rectangle.
    pub const fn viewport_rect(&self) -> Rect {
        self.viewport_rect
    }

    /// Most recently measured vertical scroll offset in logical pixels.
    pub const fn last_scroll_y(&self) -> f32 {
        self.last_scroll_y
    }
}

/// Computed viewport slice for the virtualized Completed Archive grouped list.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ArchiveVirtualSlice {
    pub start_idx: usize,
    pub end_idx: usize,
    pub top_spacer_h: f32,
    pub bottom_spacer_h: f32,
    pub total_height: f32,
    pub total_rows: usize,
}

#[derive(Debug, Clone)]
struct ArchiveGroupSpan {
    group_index: usize,
    first_flat_row: usize,
    row_count: usize,
    top_y: f32,
    height: f32,
    selected_positions: Vec<usize>,
    collapsed: bool,
}

impl ArchiveGroupSpan {
    fn row_offset_y(
        &self,
        local_row: usize,
        header_h: f32,
        unselected_h: f32,
        selected_h: f32,
    ) -> f32 {
        if local_row == 0 {
            return 0.0;
        }
        let task_rows_before = local_row - 1;
        let selected_before = self
            .selected_positions
            .partition_point(|&pos| pos < task_rows_before);
        header_h
            + (task_rows_before - selected_before) as f32 * unselected_h
            + selected_before as f32 * selected_h
    }

    fn local_row_at_y(
        &self,
        local_y: f32,
        header_h: f32,
        unselected_h: f32,
        selected_h: f32,
    ) -> usize {
        if self.row_count <= 1 || local_y < header_h {
            return 0;
        }
        let task_y = local_y - header_h;
        let task_count = self.row_count - 1;
        let task_idx = if self.selected_positions.is_empty() {
            (task_y / unselected_h).floor() as usize
        } else if self.selected_positions.len() == 1 {
            let sel = self.selected_positions[0];
            let sel_top = sel as f32 * unselected_h;
            let sel_bottom = sel_top + selected_h;
            if task_y < sel_top {
                (task_y / unselected_h).floor() as usize
            } else if task_y < sel_bottom {
                sel
            } else {
                sel + 1 + ((task_y - sel_bottom) / unselected_h).floor() as usize
            }
        } else {
            let mut lo = 0usize;
            let mut hi = task_count;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let top = self.row_offset_y(mid + 1, header_h, unselected_h, selected_h) - header_h;
                let row_h = if self.selected_positions.binary_search(&mid).is_ok() {
                    selected_h
                } else {
                    unselected_h
                };
                if top + row_h <= task_y {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            lo
        };
        1 + task_idx.min(task_count.saturating_sub(1))
    }
}

struct ArchiveVirtualIndex {
    spans: Vec<ArchiveGroupSpan>,
    total_rows: usize,
    total_height: f32,
    header_h: f32,
    unselected_h: f32,
    selected_h: f32,
}

impl ArchiveVirtualIndex {
    #[allow(clippy::too_many_arguments)]
    fn build(
        groups: &[CompletedArchiveGroup],
        collapsed_groups: &HashSet<String>,
        primary_selected_task_id: Option<Uuid>,
        selected_task_ids: &HashSet<Uuid>,
        expanded_note_ids: Option<&HashSet<Uuid>>,
        header_h: f32,
        unselected_h: f32,
        selected_h: f32,
    ) -> Self {
        let header_h = header_h.max(20.0);
        let unselected_h = unselected_h.max(20.0);
        let selected_h = selected_h.max(unselected_h);

        let mut spans = Vec::with_capacity(groups.len());
        let mut flat_cursor = 0usize;
        let mut y_cursor = 0.0f32;

        for (group_index, group) in groups.iter().enumerate() {
            let collapsed = collapsed_groups.contains(&group.group_id);
            let (row_count, selected_positions, height) = if collapsed {
                (1usize, Vec::new(), header_h)
            } else {
                let selected_positions: Vec<usize> = group
                    .tasks
                    .iter()
                    .enumerate()
                    .filter_map(|(i, row)| {
                        let is_tall = primary_selected_task_id == Some(row.task_id)
                            || selected_task_ids.contains(&row.task_id)
                            || expanded_note_ids.is_some_and(|set| set.contains(&row.task_id));
                        is_tall.then_some(i)
                    })
                    .collect();
                let task_count = group.tasks.len();
                let sel_count = selected_positions.len();
                let h = header_h
                    + (task_count - sel_count) as f32 * unselected_h
                    + sel_count as f32 * selected_h;
                (1 + task_count, selected_positions, h)
            };

            spans.push(ArchiveGroupSpan {
                group_index,
                first_flat_row: flat_cursor,
                row_count,
                top_y: y_cursor,
                height,
                selected_positions,
                collapsed,
            });
            flat_cursor += row_count;
            y_cursor += height;
        }

        Self {
            spans,
            total_rows: flat_cursor,
            total_height: y_cursor,
            header_h,
            unselected_h,
            selected_h,
        }
    }

    fn row_top_y(&self, flat_idx: usize) -> f32 {
        if flat_idx == 0 || self.spans.is_empty() {
            return 0.0;
        }
        if flat_idx >= self.total_rows {
            return self.total_height;
        }
        let span_idx = self
            .spans
            .partition_point(|s| s.first_flat_row <= flat_idx)
            .saturating_sub(1);
        let span = &self.spans[span_idx];
        let local_row = flat_idx - span.first_flat_row;
        span.top_y + span.row_offset_y(local_row, self.header_h, self.unselected_h, self.selected_h)
    }

    fn flat_index_at_y(&self, y: f32) -> usize {
        if self.total_rows == 0 || y <= 0.0 {
            return 0;
        }
        if y >= self.total_height {
            return self.total_rows - 1;
        }
        let span_idx = self
            .spans
            .partition_point(|s| s.top_y + s.height <= y)
            .min(self.spans.len() - 1);
        let span = &self.spans[span_idx];
        let local_y = (y - span.top_y).max(0.0);
        let local_row =
            span.local_row_at_y(local_y, self.header_h, self.unselected_h, self.selected_h);
        (span.first_flat_row + local_row).min(self.total_rows - 1)
    }

    fn compute_slice(
        &self,
        scroll_y: f32,
        viewport_h: f32,
        overscan: usize,
    ) -> ArchiveVirtualSlice {
        if self.total_rows == 0 {
            return ArchiveVirtualSlice {
                start_idx: 0,
                end_idx: 0,
                top_spacer_h: 0.0,
                bottom_spacer_h: 0.0,
                total_height: 0.0,
                total_rows: 0,
            };
        }
        let viewport_h = viewport_h.max(self.unselected_h);
        let max_scroll = (self.total_height - viewport_h).max(0.0);
        let vis_start = scroll_y.clamp(0.0, max_scroll);
        let vis_end = (vis_start + viewport_h).min(self.total_height);

        let first_vis = self.flat_index_at_y(vis_start);
        let last_vis = if vis_end <= vis_start {
            first_vis
        } else {
            self.flat_index_at_y((vis_end - 0.5).max(0.0))
        };

        let start_idx = first_vis.saturating_sub(overscan);
        let end_idx = (last_vis + 1 + overscan).min(self.total_rows);
        let top_spacer_h = self.row_top_y(start_idx);
        let end_y = self.row_top_y(end_idx);
        let bottom_spacer_h = (self.total_height - end_y).max(0.0);

        ArchiveVirtualSlice {
            start_idx,
            end_idx,
            top_spacer_h,
            bottom_spacer_h,
            total_height: self.total_height,
            total_rows: self.total_rows,
        }
    }

    fn resolve(&self, flat_idx: usize) -> Option<(usize, usize, bool)> {
        if flat_idx >= self.total_rows || self.spans.is_empty() {
            return None;
        }
        let span_idx = self
            .spans
            .partition_point(|s| s.first_flat_row <= flat_idx)
            .saturating_sub(1);
        let span = &self.spans[span_idx];
        Some((
            span.group_index,
            flat_idx - span.first_flat_row,
            span.collapsed,
        ))
    }
}

/// Computes the visible virtual window `[start_idx..end_idx)` and exact top/bottom spacer heights
/// for Completed Archive `groups` in O(log G) time.
#[allow(clippy::too_many_arguments)]
pub fn compute_archive_virtual_slice(
    groups: &[CompletedArchiveGroup],
    collapsed_groups: &HashSet<String>,
    selected_task_id: Option<Uuid>,
    scroll_offset_px: f32,
    viewport_h: f32,
    header_h: f32,
    unselected_h: f32,
    selected_h: f32,
    overscan: usize,
) -> ArchiveVirtualSlice {
    let empty_selected = HashSet::new();
    let index = ArchiveVirtualIndex::build(
        groups,
        collapsed_groups,
        selected_task_id,
        &empty_selected,
        None,
        header_h,
        unselected_h,
        selected_h,
    );
    index.compute_slice(scroll_offset_px, viewport_h, overscan)
}

// ===========================================================================
// 6. Completed Archive Main Stage Renderer (`render_completed_archive_stage`)
// ===========================================================================

/// Renders the independent「已完成」Completed Archive main stage (`F-55`), featuring:
/// - Emerald-green stage heading with live summary (`"今日已完成 X 项 · 累计归档 Y 项"`);
/// - Compact top-right scope switcher (`仅已完成` | `含已放弃`) and in-view keyword filter input;
/// - Collapsible time-bucket headers (`今天` / `昨天` / `本周早些时候` / `本月早些时候` / `YYYY 年 MM 月`);
/// - Viewport-virtualized list supporting 5,000+ archived records at O(1) per-frame cost;
/// - Unified status circle reopening (`ReopenTask`), row selection (`SelectTask`), and right-click
///   context menu events (`OpenContextMenu { task_id, point }`).
///
/// Preserved verbatim for backwards compatibility; callers integrating `OPT-23` multi-selection
/// (`ClickModifiers` + `&HashSet<Uuid>`) and `OPT-24` inline note expand/URL pills should prefer
/// [`render_completed_archive_stage_with_options`].
pub fn render_completed_archive_stage(
    ui: &mut Ui<'_>,
    palette: &Palette,
    snapshot: &CompletedArchiveSnapshot,
    selected_task_id: Option<Uuid>,
    state: &mut CompletedArchiveState,
    context_menu: Option<&ContextMenuState>,
) -> Vec<CompletedArchiveAction> {
    let empty_selected = HashSet::new();
    render_completed_archive_stage_with_options(
        ui,
        palette,
        snapshot,
        selected_task_id,
        &empty_selected,
        None,
        state,
        context_menu,
    )
    .into_iter()
    .filter_map(CompletedArchiveStageAction::into_legacy)
    .collect()
}

/// Upgraded Completed Archive main stage renderer (`OPT-23` + `OPT-24`):
/// - Highlights multi-selected rows from `selected_task_ids` and emits [`ClickModifiers`] on click
///   so archive tasks support `Ctrl/Cmd+Click`, `Shift+Click`, and batch inspector operations;
/// - Integrates [`crate::note_links`] note expand/collapse icon button (`note_expand_toggle_button`)
///   and inline multiline note reading card with clickable `🔗` URL hyperlink capsules.
#[allow(clippy::too_many_arguments)]
pub fn render_completed_archive_stage_with_options(
    ui: &mut Ui<'_>,
    palette: &Palette,
    snapshot: &CompletedArchiveSnapshot,
    primary_selected_task_id: Option<Uuid>,
    selected_task_ids: &HashSet<Uuid>,
    expanded_notes: Option<&mut ExpandedNotesState>,
    state: &mut CompletedArchiveState,
    context_menu: Option<&ContextMenuState>,
) -> Vec<CompletedArchiveStageAction> {
    let accent = completed_archive_accent(palette.is_dark);
    let mut actions = Vec::new();

    ui.column().fill().bg(palette.stage_bg).children(|ui| {
        render_archive_header(ui, palette, accent, snapshot, state, &mut actions);
        ui.container(Style::default().w_fill().h(1).bg(palette.row_divider));
        render_archive_virtual_list(
            ui,
            palette,
            accent,
            snapshot,
            primary_selected_task_id,
            selected_task_ids,
            expanded_notes,
            state,
            context_menu,
            &mut actions,
        );
    });

    actions
}

fn render_archive_header(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    snapshot: &CompletedArchiveSnapshot,
    state: &mut CompletedArchiveState,
    actions: &mut Vec<CompletedArchiveStageAction>,
) {
    let has_filter = !state.filter_query.trim().is_empty();
    let summary_text = if has_filter {
        format!(
            "今日已完成 {} 项 · 累计归档 {} 项 · 当前匹配 {} 项",
            snapshot.today_completed_count, snapshot.total_archived_count, snapshot.matched_count
        )
    } else {
        format!(
            "今日已完成 {} 项 · 累计归档 {} 项",
            snapshot.today_completed_count, snapshot.total_archived_count
        )
    };

    let all_collapsed = !snapshot.groups.is_empty()
        && snapshot
            .groups
            .iter()
            .all(|g| state.is_group_collapsed(&g.group_id));
    let any_collapsed = snapshot
        .groups
        .iter()
        .any(|g| state.is_group_collapsed(&g.group_id));

    ui.column()
        .w_fill()
        .px(24)
        .pt(16)
        .pb(12)
        .gap(10)
        .children(|ui| {
            // Top row: emerald title + summary on the left, scope capsules + keyword filter on right
            ui.row().w_fill().gap(12).items_center().children(|ui| {
                ui.column().w_fill().gap(3).children(|ui| {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.icon(IconName::SquareCheck).size(22).text_color(accent);
                        ui.text("已完成")
                            .text_size(24)
                            .font_bold()
                            .text_color(accent);

                        ui.row()
                            .px(7)
                            .py(2)
                            .bg(accent.alpha(if palette.is_dark { 0.22 } else { 0.12 }))
                            .border(1, accent.alpha(0.32))
                            .rounded(999)
                            .children(|ui| {
                                ui.text("归档回顾")
                                    .text_size(10)
                                    .font_semibold()
                                    .text_color(accent);
                            });
                    });

                    ui.text(&summary_text)
                        .text_size(12)
                        .text_color(palette.text_muted)
                        .truncate();
                });

                // Right-aligned compact scope capsules + keyword filter input
                ui.row().gap(8).items_center().children(|ui| {
                    // Scope segmented capsule (`仅已完成` | `含已放弃`)
                    ui.row()
                        .p(2)
                        .gap(2)
                        .items_center()
                        .bg(palette.inspector_field_bg)
                        .border(1, palette.inspector_border)
                        .rounded(8)
                        .children(|ui| {
                            for scope in CompletedArchiveScope::ALL {
                                let active = state.scope == scope;
                                if ui.key(("archive_scope", scope), |ui| {
                                    render_archive_scope_pill(
                                        ui,
                                        palette,
                                        accent,
                                        scope.label_zh(),
                                        active,
                                    )
                                }) && !active
                                {
                                    state.scope = scope;
                                    state.reset_scroll();
                                    actions.push(CompletedArchiveStageAction::ScopeChanged(scope));
                                }
                            }
                        });

                    // Compact in-view keyword filter input
                    let prev_query = state.filter_query.clone();
                    let _ = ui.key("archive_keyword_filter_input", |ui| {
                        ui.text_input(&mut state.filter_query)
                            .small()
                            .icon(IconName::Search)
                            .placeholder("筛选归档任务...")
                            .clearable()
                            .aria_label("筛选已完成归档")
                            .w(196.0)
                            .response()
                    });
                    if state.filter_query != prev_query {
                        state.reset_scroll();
                        actions.push(CompletedArchiveStageAction::FilterQueryChanged(
                            state.filter_query.clone(),
                        ));
                    }
                });
            });

            // Secondary quiet strip: reverse-chronological hint + expand/collapse all actions
            if !snapshot.groups.is_empty() {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.icon(IconName::History)
                        .size(12)
                        .text_color(palette.text_muted);
                    ui.text("按完成时间倒序分组 · 独立于顶栏「显示」过滤")
                        .text_size(11)
                        .text_color(palette.text_muted)
                        .w_fill()
                        .truncate();

                    if any_collapsed
                        && ui
                            .button("全部展开")
                            .ghost()
                            .small()
                            .aria_label("展开全部归档分组")
                            .clicked()
                    {
                        state.expand_all_groups();
                        actions.push(CompletedArchiveStageAction::ExpandAllGroups);
                    }
                    if !all_collapsed
                        && ui
                            .button("全部折叠")
                            .ghost()
                            .small()
                            .aria_label("折叠全部归档分组")
                            .clicked()
                    {
                        state.collapse_all_groups(
                            snapshot.groups.iter().map(|g| g.group_id.clone()),
                        );
                        actions.push(CompletedArchiveStageAction::CollapseAllGroups);
                    }
                });
            }
        });
}

fn render_archive_scope_pill(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    label: &str,
    active: bool,
) -> bool {
    const W: f32 = 68.0;
    const H: f32 = 24.0;
    let resp = focusable_button_canvas(ui, W, H, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(format!("归档范围：{label}"))
        .aria_value(if active { "已选中" } else { "未选中" })
        .rounded(6)
        .paint(|p| {
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            let bg: Option<Color> = if active {
                Some(if palette.is_dark {
                    accent.alpha(0.28)
                } else {
                    palette.stage_bg
                })
            } else if pressed {
                Some(palette.toolbar_pressed)
            } else if hovered {
                Some(palette.toolbar_hover)
            } else {
                None
            };
            if let Some(fill) = bg {
                p.rounded(Rect::new(0.0, 0.0, W, H), 6.0, fill);
            }
            let font = if active {
                Font::ui(11.5).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(11.5)
            };
            let color = if active {
                accent
            } else {
                palette.text_secondary
            };
            let tw = p.measure(font, label);
            let tx = (W - tw) / 2.0;
            p.text(font, (tx, 5.0), label, color);
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    canvas_activated(ui, &resp, false)
}

#[allow(clippy::too_many_arguments)]
fn render_archive_virtual_list(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    snapshot: &CompletedArchiveSnapshot,
    primary_selected_task_id: Option<Uuid>,
    selected_task_ids: &HashSet<Uuid>,
    expanded_notes: Option<&mut ExpandedNotesState>,
    state: &mut CompletedArchiveState,
    context_menu: Option<&ContextMenuState>,
    actions: &mut Vec<CompletedArchiveStageAction>,
) {
    if snapshot.groups.is_empty() {
        state.last_total_rows = 0;
        state.last_rendered_range = 0..0;
        render_archive_empty_state(ui, palette, accent, snapshot, state, actions);
        return;
    }

    let (_, window_h) = ui.window_size();
    let prev_viewport = state.viewport_rect;
    let prev_content = state.content_rect;
    let viewport_h = if prev_viewport.h > 1.0 {
        prev_viewport.h
    } else {
        (window_h - 140.0).max(240.0)
    };
    let pointer_in_viewport = ui
        .pointer()
        .is_some_and(|(px, py)| prev_viewport.h > 1.0 && prev_viewport.contains(px, py));
    let wheel_dy = if pointer_in_viewport {
        ui.input().scroll
    } else {
        0.0
    };

    let expanded_note_ids = expanded_notes
        .as_deref()
        .map(ExpandedNotesState::expanded_ids);
    let virtual_index = ArchiveVirtualIndex::build(
        &snapshot.groups,
        &state.collapsed_groups,
        primary_selected_task_id,
        selected_task_ids,
        expanded_note_ids,
        state.header_slot_h.max(28.0),
        state.unselected_row_h.max(36.0),
        state.selected_row_h.max(64.0),
    );
    state.last_total_rows = virtual_index.total_rows;

    let mut measured_header_h: Option<f32> = None;
    let mut measured_unselected_h: Option<f32> = None;
    let mut measured_selected_h: Option<f32> = None;
    let mut rendered_range = 0..0;
    let mut toggled_groups: Vec<String> = Vec::new();
    let mut toggled_notes: Vec<Uuid> = Vec::new();
    let is_multi_select_active = selected_task_ids.len() > 1;

    let (content_rect, viewport_resp) = ui.column().fill().children_with_response(|ui| {
        ui.key(("completed_archive_scroll", state.scroll_epoch), |ui| {
            let (content_rect, _scroll_resp) = ui.scroll().fill().children_with_response(|ui| {
                let (_, anchor_resp) = ui.column().w_fill().h(0).children_with_response(|_| {});
                let anchor_rect = anchor_resp.rect();
                let raw_scroll_y = if prev_viewport.h > 1.0 && anchor_rect.w > 0.0 {
                    (prev_viewport.y - anchor_rect.y).max(0.0)
                } else if prev_viewport.h > 1.0 && prev_content.h > 1.0 {
                    (prev_viewport.y - prev_content.y).max(0.0)
                } else {
                    0.0
                };
                state.last_scroll_y = raw_scroll_y;

                let effective_scroll_y = (raw_scroll_y + wheel_dy).max(0.0);
                let slice = virtual_index.compute_slice(
                    effective_scroll_y,
                    viewport_h,
                    ARCHIVE_VIRTUAL_OVERSCAN_ROWS,
                );
                rendered_range = slice.start_idx..slice.end_idx;

                let (_, content_resp) = ui
                    .column()
                    .w_fill()
                    .px(16)
                    .pt(4)
                    .pb(24)
                    .children_with_response(|ui| {
                        if slice.top_spacer_h > 0.0 {
                            ui.container(Style::default().w_fill().h(slice.top_spacer_h));
                        }

                        for flat_idx in slice.start_idx..slice.end_idx {
                            let Some((group_index, local_row, collapsed)) =
                                virtual_index.resolve(flat_idx)
                            else {
                                continue;
                            };
                            let group = &snapshot.groups[group_index];

                            if local_row == 0 {
                                let resp = ui.key(("archive_group_hdr", &group.group_id), |ui| {
                                    let (toggled, hdr_resp) = render_archive_group_header(
                                        ui, palette, accent, group, collapsed,
                                    );
                                    if toggled {
                                        toggled_groups.push(group.group_id.clone());
                                    }
                                    hdr_resp
                                });
                                let h = resp.rect().h;
                                if h.is_finite() && (24.0..=80.0).contains(&h) {
                                    measured_header_h = Some(h);
                                }
                            } else {
                                let row_in_group = local_row - 1;
                                let row = &group.tasks[row_in_group];
                                let is_primary = primary_selected_task_id == Some(row.task_id);
                                let is_selected =
                                    is_primary || selected_task_ids.contains(&row.task_id);
                                let is_multi_selected = is_selected && is_multi_select_active;
                                let is_note_expanded =
                                    expanded_note_ids.is_some_and(|set| set.contains(&row.task_id));
                                let next_row = group.tasks.get(row_in_group + 1);
                                let next_is_task = next_row.is_some();
                                let next_is_selected = next_row.is_some_and(|n| {
                                    primary_selected_task_id == Some(n.task_id)
                                        || selected_task_ids.contains(&n.task_id)
                                });

                                let resp = ui.key(
                                    ("archive_task_row", &group.group_id, row.task_id),
                                    |ui| {
                                        let (_, slot_resp) =
                                            ui.column().w_fill().children_with_response(|ui| {
                                                let note_toggled = render_archive_task_row(
                                                    ui,
                                                    palette,
                                                    accent,
                                                    row,
                                                    is_primary,
                                                    is_selected,
                                                    is_multi_selected,
                                                    is_note_expanded,
                                                    snapshot.today,
                                                    context_menu,
                                                    actions,
                                                );
                                                if note_toggled {
                                                    toggled_notes.push(row.task_id);
                                                }
                                                if !is_selected && next_is_task && !next_is_selected
                                                {
                                                    ui.row().w_fill().px(14).children(|ui| {
                                                        ui.container(
                                                            Style::default()
                                                                .w_fill()
                                                                .h(1)
                                                                .bg(palette.row_divider),
                                                        );
                                                    });
                                                } else if next_is_task {
                                                    ui.container(Style::default().w_fill().h(3));
                                                }
                                            });
                                        slot_resp
                                    },
                                );
                                let h = resp.rect().h;
                                if h.is_finite() && h > 10.0 && !is_note_expanded {
                                    if is_selected && (54.0..=260.0).contains(&h) {
                                        measured_selected_h = Some(h);
                                    } else if !is_selected && (24.0..=140.0).contains(&h) {
                                        measured_unselected_h = Some(h);
                                    }
                                }
                            }
                        }

                        if slice.bottom_spacer_h > 0.0 {
                            ui.container(Style::default().w_fill().h(slice.bottom_spacer_h));
                        }
                    });
                content_resp.rect()
            });
            content_rect
        })
    });

    for group_id in toggled_groups {
        state.toggle_group_collapsed(&group_id);
        actions.push(CompletedArchiveStageAction::ToggleGroupCollapsed(group_id));
    }
    if let Some(notes_state) = expanded_notes {
        for task_id in toggled_notes {
            notes_state.toggle(task_id);
        }
    }

    state.viewport_rect = viewport_resp.rect();
    state.content_rect = content_rect;
    state.last_rendered_range = rendered_range;
    if let Some(h) = measured_header_h
        && (h - state.header_slot_h).abs() > 1.0
    {
        state.header_slot_h = h;
    }
    if let Some(h) = measured_unselected_h
        && (h - state.unselected_row_h).abs() > 1.0
    {
        state.unselected_row_h = h;
    }
    if let Some(h) = measured_selected_h
        && (h - state.selected_row_h).abs() > 1.0
    {
        state.selected_row_h = h;
    }
}

fn render_archive_group_header(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    group: &CompletedArchiveGroup,
    collapsed: bool,
) -> (bool, Response) {
    let header_color = match group.key {
        CompletedBucketKey::Today => accent,
        CompletedBucketKey::Yesterday => palette.text_primary,
        CompletedBucketKey::EarlierThisWeek
        | CompletedBucketKey::EarlierThisMonth
        | CompletedBucketKey::YearMonth { .. } => palette.text_secondary,
    };
    let aria = format!("折叠或展开归档分组：{}", group.title);
    let count_text = format!("{} 项", group.tasks.len());

    let (chevron_clicked, resp) = ui
        .row()
        .w_fill()
        .px(10)
        .pt(10)
        .pb(6)
        .gap(6)
        .items_center()
        .rounded(6)
        .hover(|h| h.bg(palette.row_hover))
        .children_with_response(|ui| {
            let chev = ui.key(("archive_group_chev", &group.group_id), |ui| {
                chevron_toggle_button(ui, palette, collapsed, &aria)
            });

            ui.text(&group.title)
                .text_size(13)
                .font_bold()
                .text_color(header_color)
                .truncate();

            ui.row()
                .px(6)
                .py(1)
                .bg(if group.key == CompletedBucketKey::Today {
                    accent.alpha(if palette.is_dark { 0.22 } else { 0.12 })
                } else {
                    palette.outline_badge_bg
                })
                .rounded(999)
                .children(|ui| {
                    ui.text(&count_text).text_size(10).font_medium().text_color(
                        if group.key == CompletedBucketKey::Today {
                            accent
                        } else {
                            palette.text_muted
                        },
                    );
                });

            ui.spacer();
            chev
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(
        &resp,
        if collapsed {
            format!("点击展开「{}」（{} 项）", group.title, group.tasks.len())
        } else {
            format!("点击折叠「{}」", group.title)
        },
    );
    (chevron_clicked || resp.clicked(), resp)
}

#[allow(clippy::too_many_arguments)]
fn render_archive_task_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    row: &CompletedArchiveRow,
    is_primary: bool,
    is_selected: bool,
    is_multi_selected: bool,
    is_note_expanded: bool,
    today: NaiveDate,
    context_menu: Option<&ContextMenuState>,
    actions: &mut Vec<CompletedArchiveStageAction>,
) -> bool {
    let time_label = format_archive_timestamp(row.closed_at_local, today, row.lifecycle_status);
    let is_dropped = row.lifecycle_status == TaskLifecycleStatus::Dropped;
    let note_text = row.note.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let has_note = note_text.is_some();
    let note_preview = first_note_line(row.note.as_deref());
    let mut row_action: Option<CompletedArchiveStageAction> = None;
    let mut note_toggled = false;
    let mut child_interacted = false;

    let multi_select_border =
        palette
            .toolbar_active_fg
            .alpha(if palette.is_dark { 0.45 } else { 0.32 });

    let (_, resp) = if is_primary && !is_multi_selected {
        ui.column()
            .w_fill()
            .px(14)
            .py(10)
            .gap(6)
            .bg(palette.selected_card_bg)
            .rounded(10)
            .children_with_response(|ui| {
                // Row 1: status circle, title, dropped badge, note toggle icon, exact timestamp
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    if ui.key(("archive_circle", row.task_id), |ui| {
                        completion_circle_button_with_spec(
                            ui,
                            ("archive", row.task_id),
                            &row.title,
                            row.status_circle_spec(),
                            palette,
                        )
                        .0
                    }) {
                        row_action = Some(CompletedArchiveStageAction::ReopenTask(row.task_id));
                        child_interacted = true;
                    }

                    ui.text(&row.title)
                        .text_size(14)
                        .font_medium()
                        .text_color(palette.selected_card_fg)
                        .w_fill()
                        .truncate();

                    if is_dropped {
                        render_dropped_micro_badge(ui, palette);
                    }

                    if has_note {
                        let (toggled, _) = note_expand_toggle_button(
                            ui,
                            palette,
                            row.task_id,
                            true,
                            is_note_expanded,
                            true,
                            false,
                        );
                        if toggled {
                            note_toggled = true;
                            child_interacted = true;
                            if row_action.is_none() {
                                row_action = Some(CompletedArchiveStageAction::ToggleNoteExpanded(
                                    row.task_id,
                                ));
                            }
                        }
                    }

                    ui.row().gap(4).items_center().children(|ui| {
                        ui.icon(IconName::Clock).size(11).text_color(if is_dropped {
                            palette.selected_meta_fg
                        } else {
                            accent
                        });
                        ui.text(&time_label).text_size(11).font_medium().text_color(
                            if is_dropped {
                                palette.selected_meta_fg
                            } else {
                                accent
                            },
                        );
                    });
                });

                // Row 2: project capsule + tags
                if row.project_path.is_some() || !row.tag_titles.is_empty() {
                    ui.row()
                        .w_fill()
                        .pl(32)
                        .gap(6)
                        .items_center()
                        .children(|ui| {
                            if let Some(project) = row.project_path.as_deref() {
                                render_project_micro_capsule(ui, palette, project, true);
                            }
                            render_tag_capsules(ui, palette, &row.tag_titles, true);
                        });
                }

                // Row 3: full inline expanded note reading card OR compact 1-line preview + URL pills
                if is_note_expanded
                    && let Some(full_note) = row.note.as_deref().filter(|s| !s.trim().is_empty())
                {
                    let card = render_inline_expanded_note_card_with_palette(
                        ui,
                        palette,
                        row.task_id,
                        full_note,
                        true,
                        32.0,
                        false,
                    );
                    if card.card_response.clicked()
                        || card.control_responses.iter().any(Response::clicked)
                    {
                        child_interacted = true;
                    }
                    if let Some(card_act) = card.action {
                        child_interacted = true;
                        match card_act {
                            ExpandedNoteCardAction::OpenUrl(url) => {
                                row_action = Some(CompletedArchiveStageAction::OpenNoteUrl {
                                    task_id: row.task_id,
                                    url,
                                });
                            }
                            ExpandedNoteCardAction::Collapse(_) => {
                                note_toggled = true;
                                row_action = Some(CompletedArchiveStageAction::ToggleNoteExpanded(
                                    row.task_id,
                                ));
                            }
                            ExpandedNoteCardAction::EditNote(_) => {
                                row_action =
                                    Some(CompletedArchiveStageAction::EditTaskNote(row.task_id));
                            }
                        }
                    }
                } else {
                    if let Some(line) = note_preview {
                        ui.row().w_fill().pl(32).items_center().children(|ui| {
                            ui.text(line)
                                .text_size(12)
                                .text_color(palette.selected_meta_fg)
                                .truncate();
                        });
                    }
                    let note_urls = extract_note_urls_from_opt(row.note.as_deref());
                    if !note_urls.is_empty() {
                        ui.row().w_fill().pl(32).children(|ui| {
                            let pills = render_note_link_pills_with_palette(
                                ui,
                                palette,
                                ("archive_selected_links", row.task_id),
                                &note_urls,
                                true,
                                false,
                            );
                            if let Some(url) = pills.clicked_url {
                                child_interacted = true;
                                if row_action.is_none() {
                                    row_action = Some(CompletedArchiveStageAction::OpenNoteUrl {
                                        task_id: row.task_id,
                                        url,
                                    });
                                }
                            }
                        });
                    }
                }
            })
    } else {
        ui.column()
            .w_fill()
            .px(14)
            .py(9)
            .gap(4)
            .rounded(8)
            .when(is_selected, |s| s.bg(palette.selected_card_bg))
            .when(is_multi_selected, |s| s.border(1, multi_select_border))
            .when(!is_selected, |s| s.hover(|h| h.bg(palette.row_hover)))
            .children_with_response(|ui| {
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    if ui.key(("archive_circle", row.task_id), |ui| {
                        completion_circle_button_with_spec(
                            ui,
                            ("archive", row.task_id),
                            &row.title,
                            row.status_circle_spec(),
                            palette,
                        )
                        .0
                    }) {
                        row_action = Some(CompletedArchiveStageAction::ReopenTask(row.task_id));
                        child_interacted = true;
                    }

                    // Center title + metadata line (project capsule & tags)
                    ui.column().w_fill().gap(3).children(|ui| {
                        ui.text(&row.title)
                            .text_size(13.5)
                            .font_medium()
                            .text_color(if is_selected {
                                palette.selected_card_fg
                            } else if is_dropped {
                                palette.text_muted
                            } else {
                                palette.text_primary
                            })
                            .truncate();

                        if row.project_path.is_some() || !row.tag_titles.is_empty() {
                            ui.row().w_fill().gap(5).items_center().children(|ui| {
                                if let Some(project) = row.project_path.as_deref() {
                                    render_project_micro_capsule(ui, palette, project, is_selected);
                                }
                                render_tag_capsules(ui, palette, &row.tag_titles, is_selected);
                            });
                        }
                    });

                    // Trailing note toggle icon + status micro-badge + completion timestamp
                    ui.row().gap(6).items_center().children(|ui| {
                        if has_note {
                            let (toggled, _) = note_expand_toggle_button(
                                ui,
                                palette,
                                row.task_id,
                                true,
                                is_note_expanded,
                                is_selected,
                                false,
                            );
                            if toggled {
                                note_toggled = true;
                                child_interacted = true;
                                if row_action.is_none() {
                                    row_action =
                                        Some(CompletedArchiveStageAction::ToggleNoteExpanded(
                                            row.task_id,
                                        ));
                                }
                            }
                        }
                        if is_dropped {
                            render_dropped_micro_badge(ui, palette);
                        }
                        ui.text(&time_label)
                            .text_size(11.5)
                            .font_medium()
                            .text_color(if is_dropped {
                                if is_selected {
                                    palette.selected_meta_fg
                                } else {
                                    palette.text_muted
                                }
                            } else if row.closed_at_local.date() == today {
                                accent
                            } else if is_selected {
                                palette.selected_meta_fg
                            } else {
                                palette.text_muted
                            });
                    });
                });

                // Inline expanded multiline note reading card + clickable URL capsules (`OPT-08` / `OPT-24`)
                if is_note_expanded
                    && let Some(full_note) = row.note.as_deref().filter(|s| !s.trim().is_empty())
                {
                    let card = render_inline_expanded_note_card_with_palette(
                        ui,
                        palette,
                        row.task_id,
                        full_note,
                        is_selected,
                        32.0,
                        false,
                    );
                    if card.card_response.clicked()
                        || card.control_responses.iter().any(Response::clicked)
                    {
                        child_interacted = true;
                    }
                    if let Some(card_act) = card.action {
                        child_interacted = true;
                        match card_act {
                            ExpandedNoteCardAction::OpenUrl(url) => {
                                row_action = Some(CompletedArchiveStageAction::OpenNoteUrl {
                                    task_id: row.task_id,
                                    url,
                                });
                            }
                            ExpandedNoteCardAction::Collapse(_) => {
                                note_toggled = true;
                                row_action = Some(CompletedArchiveStageAction::ToggleNoteExpanded(
                                    row.task_id,
                                ));
                            }
                            ExpandedNoteCardAction::EditNote(_) => {
                                row_action =
                                    Some(CompletedArchiveStageAction::EditTaskNote(row.task_id));
                            }
                        }
                    }
                }
            })
    };

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }

    if let Some(point) = detect_secondary_click_point(ui, &resp, context_menu, false) {
        actions.push(CompletedArchiveStageAction::OpenContextMenu {
            task_id: row.task_id,
            point,
        });
    } else if let Some(action) = row_action {
        actions.push(action);
    } else if !child_interacted && resp.clicked() {
        let modifiers = ClickModifiers {
            ctrl_or_cmd: ui.input().command,
            shift: ui.input().shift,
        };
        actions.push(CompletedArchiveStageAction::SelectTask {
            task_id: row.task_id,
            modifiers,
        });
    }

    note_toggled
}

fn render_project_micro_capsule(
    ui: &mut Ui<'_>,
    palette: &Palette,
    project_path: &str,
    selected: bool,
) {
    let bg = if selected {
        palette
            .stage_bg
            .alpha(if palette.is_dark { 0.25 } else { 0.65 })
    } else {
        palette.outline_badge_bg
    };
    let fg = if selected {
        palette.selected_meta_fg
    } else {
        palette.text_secondary
    };
    ui.row()
        .px(6)
        .py(1)
        .gap(3)
        .items_center()
        .bg(bg)
        .rounded(999)
        .children(|ui| {
            ui.icon(IconName::Folder).size(10).text_color(fg);
            ui.text(project_path)
                .text_size(10.5)
                .font_medium()
                .text_color(fg)
                .truncate();
        });
}

fn render_tag_capsules(ui: &mut Ui<'_>, palette: &Palette, tag_titles: &[String], selected: bool) {
    const MAX_TAGS: usize = 3;
    let visible = tag_titles.len().min(MAX_TAGS);
    let tag_fg = if selected {
        palette.selected_meta_fg
    } else {
        palette.text_muted
    };
    let tag_bg = if selected {
        palette
            .stage_bg
            .alpha(if palette.is_dark { 0.18 } else { 0.45 })
    } else {
        palette.inspector_pill_bg
    };

    for tag in &tag_titles[..visible] {
        ui.row()
            .px(6)
            .py(1)
            .gap(3)
            .items_center()
            .bg(tag_bg)
            .rounded(999)
            .children(|ui| {
                ui.icon(IconName::Tag).size(9.5).text_color(tag_fg);
                ui.text(tag).text_size(10.5).text_color(tag_fg);
            });
    }

    let overflow = tag_titles.len().saturating_sub(MAX_TAGS);
    if overflow > 0 {
        ui.row().px(5).py(1).bg(tag_bg).rounded(999).children(|ui| {
            ui.text(format!("+{overflow}"))
                .text_size(10)
                .font_medium()
                .text_color(tag_fg);
        });
    }
}

fn render_dropped_micro_badge(ui: &mut Ui<'_>, palette: &Palette) {
    ui.row()
        .px(6)
        .py(1)
        .bg(palette
            .status_dropped
            .alpha(if palette.is_dark { 0.22 } else { 0.16 }))
        .rounded(999)
        .children(|ui| {
            ui.text("已放弃")
                .text_size(10)
                .font_medium()
                .text_color(palette.text_muted);
        });
}

fn render_archive_empty_state(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    snapshot: &CompletedArchiveSnapshot,
    state: &mut CompletedArchiveState,
    actions: &mut Vec<CompletedArchiveStageAction>,
) {
    let has_filter = !state.filter_query.trim().is_empty();
    let title = if has_filter {
        "没有匹配的归档任务"
    } else if snapshot.scope == CompletedArchiveScope::CompletedOnly {
        "还没有已完成的任务"
    } else {
        "还没有已归档的任务"
    };
    let description = if has_filter {
        "尝试换个关键词，或清空筛选框查看全部已完成记录。"
    } else {
        "完成任意任务后，战果会自动按「今天 / 昨天 / 本周 / 本月 / 历史月份」倒序归档至此。"
    };

    ui.column()
        .fill()
        .items_center()
        .justify_center()
        .px(32)
        .gap(10)
        .children(|ui| {
            ui.row()
                .w(48)
                .h(48)
                .items_center()
                .justify_center()
                .bg(accent.alpha(if palette.is_dark { 0.18 } else { 0.12 }))
                .rounded(14)
                .children(|ui| {
                    ui.icon(IconName::SquareCheck).size(24).text_color(accent);
                });

            ui.text(title)
                .text_size(16)
                .font_semibold()
                .text_color(palette.text_primary);

            ui.text(description)
                .text_size(12.5)
                .text_color(palette.text_muted);

            if has_filter
                && ui
                    .button("清除筛选")
                    .ghost()
                    .small()
                    .aria_label("清除归档筛选关键词")
                    .clicked()
            {
                state.filter_query.clear();
                state.reset_scroll();
                actions.push(CompletedArchiveStageAction::FilterQueryChanged(
                    String::new(),
                ));
            }
        });
}

// ===========================================================================
// 7. Unit & CPUI Offscreen Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use chrono::{FixedOffset, NaiveDate, TimeZone, Utc};
    use cpui::accesskit::Role;
    use cpui::{App, Context, Offscreen, Theme, Ui};
    use fovea_core::{
        DOABLE_TODAY_TITLE, EffectiveTaskAttributes, OrderMode, Storage, Tag, TagStatus, Task,
        TaskAvailability, TaskItemView, TaskLifecycleStatus, UtcTimestamp,
    };
    use uuid::Uuid;

    use super::{
        CompletedArchiveAction, CompletedArchiveScope, CompletedArchiveSnapshot,
        CompletedArchiveState, CompletedBucketKey, PinnedAccentColor, PinnedPerspectiveId,
        PinnedRailItemView, PinnedRailState, RailExtensionAction, SETTING_PINNED_PERSPECTIVES,
        build_completed_archive_snapshot_in_tz, compute_archive_virtual_slice,
        derive_perspective_accent, format_archive_timestamp, render_completed_archive_stage,
        render_perspective_pin_star_button, render_rail_extension_section,
        resolve_closed_timestamp, truncate_rail_label,
    };
    use crate::context_menu::Point;
    use crate::perspective_ui::PerspectiveOutlineItem;
    use crate::theme::Palette;

    fn utc_ts(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> UtcTimestamp {
        let dt = Utc
            .with_ymd_and_hms(y, m, d, hh, mm, ss)
            .single()
            .expect("valid UTC timestamp");
        UtcTimestamp::from_datetime(dt).expect("UtcTimestamp in range")
    }

    fn fixed_tz_plus8() -> FixedOffset {
        FixedOffset::east_opt(8 * 3600).expect("+08:00 offset")
    }

    fn ts_plus8(y: i32, m: u32, d: u32, hh: u32, mm: u32) -> UtcTimestamp {
        let local = fixed_tz_plus8()
            .with_ymd_and_hms(y, m, d, hh, mm, 0)
            .single()
            .expect("valid +08:00 timestamp");
        UtcTimestamp::from_datetime(local.with_timezone(&Utc)).expect("UtcTimestamp")
    }

    fn make_task_item(
        id: Uuid,
        title: &str,
        status: TaskLifecycleStatus,
        closed_at: Option<UtcTimestamp>,
        modified_at: UtcTimestamp,
        project_title: Option<&str>,
        tags: &[&str],
    ) -> TaskItemView {
        let (completed_at, dropped_at) = match status {
            TaskLifecycleStatus::Active => (None, None),
            TaskLifecycleStatus::Completed => (closed_at, None),
            TaskLifecycleStatus::Dropped => (None, closed_at),
        };
        let created_at = utc_ts(2025, 1, 1, 0, 0, 0);
        let tag_models = tags
            .iter()
            .enumerate()
            .map(|(i, name)| Tag {
                id: Uuid::new_v4(),
                title: (*name).to_string(),
                sort_key: format!("a{i}"),
                parent_tag_id: None,
                status: TagStatus::Active,
                children_mutually_exclusive: false,
                created_at: created_at.clone(),
                modified_at: created_at.clone(),
                deleted_at: None,
            })
            .collect();

        TaskItemView {
            task: Task {
                id,
                title: title.to_string(),
                note: None,
                project_id: project_title.map(|_| Uuid::new_v4()),
                parent_task_id: None,
                order_mode: OrderMode::Parallel,
                sort_key: "a0".to_string(),
                defer_at: None,
                planned_at: None,
                due_at: None,
                flagged: false,
                estimated_minutes: None,
                repeat_rule: None,
                notification_offsets_json: None,
                completed_at,
                dropped_at,
                created_at,
                modified_at,
                deleted_at: None,
            },
            project_title: project_title.map(str::to_string),
            project_type: None,
            project_status: None,
            has_closed_ancestor: false,
            tags: tag_models,
            effective: EffectiveTaskAttributes::default(),
            due_soon_days: 2,
            availability: match status {
                TaskLifecycleStatus::Active => TaskAvailability::Available,
                TaskLifecycleStatus::Completed => TaskAvailability::Completed,
                TaskLifecycleStatus::Dropped => TaskAvailability::Dropped,
            },
            block_reason: None,
            is_next_action: false,
            subtask_count: 0,
            completed_subtask_count: 0,
            depth: 0,
        }
    }

    fn headless_context(theme: Theme) -> Context {
        Context::new(theme)
    }

    fn find_node_bounds(ctx: &Context, role: Role, label: &str) -> Option<cpui::accesskit::Rect> {
        let update = ctx.accessibility();
        update.nodes.iter().find_map(|(_, node)| {
            if node.role() == role && node.label() == Some(label) {
                node.bounds()
            } else {
                None
            }
        })
    }

    fn find_text_bounds(ctx: &Context, text: &str) -> Option<cpui::accesskit::Rect> {
        let update = ctx.accessibility();
        update.nodes.iter().find_map(|(_, node)| {
            if node.value() == Some(text) || node.label() == Some(text) {
                node.bounds()
            } else {
                None
            }
        })
    }

    fn has_text(ctx: &Context, needle: &str) -> bool {
        let update = ctx.accessibility();
        update.nodes.iter().any(|(_, node)| {
            node.value().is_some_and(|v| v.contains(needle))
                || node.label().is_some_and(|l| l.contains(needle))
        })
    }

    fn click_bounds<A: App>(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut A,
        bounds: cpui::accesskit::Rect,
    ) {
        let cx = ((bounds.x0 + bounds.x1) * 0.5) as f32;
        let cy = ((bounds.y0 + bounds.y1) * 0.5) as f32;
        ctx.input.pointer = Some((cx, cy));
        ctx.input.pressed = true;
        ctx.input.down = true;
        let _ = ctx.frame(target, app);
        ctx.input.pressed = false;
        ctx.input.down = false;
        ctx.input.released = true;
        let _ = ctx.frame(target, app);
        ctx.input.released = false;
    }

    fn right_click_bounds<A: App>(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut A,
        bounds: cpui::accesskit::Rect,
    ) -> Point {
        let cx = ((bounds.x0 + bounds.x1) * 0.5) as f32;
        let cy = ((bounds.y0 + bounds.y1) * 0.5) as f32;
        // Hover first so `response.hovered()` is true on the secondary click frame.
        ctx.input.pointer = Some((cx, cy));
        let _ = ctx.frame(target, app);
        ctx.input.secondary = true;
        let _ = ctx.frame(target, app);
        ctx.input.secondary = false;
        Point::new(cx, cy)
    }

    // -----------------------------------------------------------------------
    // 1. PinnedRailState Unit Tests
    // -----------------------------------------------------------------------

    #[test]
    fn pinned_rail_state_pin_unpin_toggle_and_order_preservation() {
        let mut state = PinnedRailState::new();
        let p1 = PinnedPerspectiveId::Custom(Uuid::new_v4());
        let p2 = PinnedPerspectiveId::Custom(Uuid::new_v4());
        let today = PinnedPerspectiveId::BuiltInToday;

        assert!(state.is_empty());
        assert!(state.pin(today));
        assert!(!state.pin(today), "duplicate pin must be idempotent");
        assert!(state.pin(p1));
        assert!(state.pin(p2));
        assert_eq!(state.ids(), vec![today, p1, p2]);
        assert!(state.is_pinned(p1));

        // Reorder p2 to front
        assert!(state.reorder_pinned(p2, 0));
        assert_eq!(state.ids(), vec![p2, today, p1]);
        assert!(!state.reorder_pinned(p2, 0), "no-op reorder returns false");

        // Toggle unpins then re-pins at end
        assert!(!state.toggle_pin(today));
        assert!(!state.is_pinned(today));
        assert_eq!(state.ids(), vec![p2, p1]);

        assert!(state.toggle_pin(today));
        assert_eq!(state.ids(), vec![p2, p1, today]);

        // Unpin nonexistent returns false
        assert!(!state.unpin(PinnedPerspectiveId::Custom(Uuid::new_v4())));
        assert!(state.unpin(p1));
        assert_eq!(state.ids(), vec![p2, today]);
    }

    #[test]
    fn pinned_rail_state_prunes_deleted_custom_perspectives_keeping_builtin() {
        let mut state = PinnedRailState::new();
        let alive_a = Uuid::new_v4();
        let deleted_b = Uuid::new_v4();
        let alive_c = Uuid::new_v4();
        let deleted_d = Uuid::new_v4();

        state.pin(PinnedPerspectiveId::BuiltInToday);
        state.pin(PinnedPerspectiveId::Custom(alive_a));
        state.pin(PinnedPerspectiveId::Custom(deleted_b));
        state.pin(PinnedPerspectiveId::Custom(alive_c));
        state.pin(PinnedPerspectiveId::Custom(deleted_d));

        let valid = HashSet::from([alive_a, alive_c]);
        let pruned = state.prune_deleted(&valid);
        assert_eq!(pruned, 2);
        assert_eq!(
            state.ids(),
            vec![
                PinnedPerspectiveId::BuiltInToday,
                PinnedPerspectiveId::Custom(alive_a),
                PinnedPerspectiveId::Custom(alive_c),
            ]
        );
        assert_eq!(state.prune_deleted(&valid), 0);
    }

    #[test]
    fn pinned_rail_state_sqlite_settings_roundtrip_and_lossy_recovery() {
        let mut storage = Storage::open_in_memory().expect("in-memory SQLite");
        let empty = PinnedRailState::load_from_storage(&storage).expect("load default empty");
        assert!(empty.is_empty());

        let mut state = PinnedRailState::new();
        let p1 = Uuid::new_v4();
        let p2 = Uuid::new_v4();
        let p3 = Uuid::new_v4();
        state.pin(PinnedPerspectiveId::BuiltInToday);
        state.pin_with_accent(
            PinnedPerspectiveId::Custom(p1),
            Some(PinnedAccentColor::Amber),
        );
        state.pin_with_accent(
            PinnedPerspectiveId::Custom(p2),
            Some(PinnedAccentColor::CustomHex(0xE11D48)),
        );
        state.pin(PinnedPerspectiveId::Custom(p3));

        state.save_to_storage(&mut storage).expect("save pinned");
        let raw_setting = storage
            .get_setting_string(SETTING_PINNED_PERSPECTIVES)
            .expect("read raw setting")
            .expect("setting exists");
        assert!(raw_setting.contains("builtin:today"));
        assert!(raw_setting.contains("@amber"));
        assert!(raw_setting.contains("@#E11D48"));

        let reloaded = PinnedRailState::load_from_storage(&storage).expect("reload pinned");
        assert_eq!(reloaded, state);
        assert_eq!(
            reloaded.custom_accent(PinnedPerspectiveId::Custom(p1)),
            Some(PinnedAccentColor::Amber)
        );
        assert_eq!(
            reloaded.custom_accent(PinnedPerspectiveId::Custom(p2)),
            Some(PinnedAccentColor::CustomHex(0xE11D48))
        );
        assert_eq!(
            reloaded.custom_accent(PinnedPerspectiveId::Custom(p3)),
            None
        );

        // Lossy parser tolerates corrupt tokens, whitespace, unknown accents, and duplicates.
        let malformed = format!(
            " ; builtin:today ; not-a-uuid ; custom:{p1}@unknown_color ; builtin:today ; {p2}@emerald "
        );
        let parsed = PinnedRailState::from_persisted_lossy(&malformed);
        assert_eq!(
            parsed.ids(),
            vec![
                PinnedPerspectiveId::BuiltInToday,
                PinnedPerspectiveId::Custom(p1),
                PinnedPerspectiveId::Custom(p2),
            ]
        );
        assert_eq!(parsed.custom_accent(PinnedPerspectiveId::Custom(p1)), None);
        assert_eq!(
            parsed.custom_accent(PinnedPerspectiveId::Custom(p2)),
            Some(PinnedAccentColor::Emerald)
        );
    }

    #[test]
    fn pinned_rail_shortcut_slots_and_stable_accent_derivation() {
        let mut state = PinnedRailState::new();
        let p1 = PinnedPerspectiveId::Custom(Uuid::new_v4());
        let p2 = PinnedPerspectiveId::Custom(Uuid::new_v4());
        let p3 = PinnedPerspectiveId::Custom(Uuid::new_v4());

        assert_eq!(state.pinned_at_shortcut_slot(0), None);
        state.pin(PinnedPerspectiveId::BuiltInToday);
        state.pin(p1);
        state.pin(p2);
        state.pin(p3);

        // Slot 0 -> Ctrl+8, Slot 1 -> Ctrl+9
        assert_eq!(
            state.pinned_at_shortcut_slot(0),
            Some(PinnedPerspectiveId::BuiltInToday)
        );
        assert_eq!(state.pinned_at_shortcut_slot(1), Some(p1));
        assert_eq!(state.pinned_at_shortcut_slot(2), Some(p2));
        assert_eq!(state.pinned_at_shortcut_slot(99), None);

        assert_eq!(
            state.shortcut_hint_for(PinnedPerspectiveId::BuiltInToday),
            Some("Ctrl+8")
        );
        assert_eq!(state.shortcut_hint_for(p1), Some("Ctrl+9"));
        assert_eq!(state.shortcut_hint_for(p2), None);

        // Stable deterministic accent derivation
        let c1 = derive_perspective_accent(p1, "快速行动 ≤15m", false);
        let c2 = derive_perspective_accent(p2, "快速行动 ≤15m", false);
        assert_eq!(c1, c2, "identical titles must derive identical colors");
        assert_eq!(
            derive_perspective_accent(PinnedPerspectiveId::BuiltInToday, "任意标题", false),
            PinnedAccentColor::Teal.resolve(false)
        );

        // Resolve views cleanly ignores deleted perspectives not present in outline items
        let outline = vec![PerspectiveOutlineItem {
            id: p1.custom_id().unwrap(),
            title: "等待回复".to_string(),
            icon: Some("⏳".to_string()),
            sort_key: "a0".to_string(),
            matched_count: 4,
            summary: "按项目".to_string(),
        }];
        let resolved = state.resolve_item_views(7, &outline);
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].id, PinnedPerspectiveId::BuiltInToday);
        assert_eq!(resolved[0].matched_count, 7);
        assert_eq!(resolved[0].shortcut_label.as_deref(), Some("Ctrl+8"));
        assert_eq!(resolved[1].id, p1);
        assert_eq!(resolved[1].title, "等待回复");
        assert_eq!(resolved[1].shortcut_label.as_deref(), Some("Ctrl+9"));
    }

    #[test]
    fn rail_label_truncation_handles_cjk_and_ascii_safely() {
        assert_eq!(truncate_rail_label("今天可做", 8), "今天可做");
        assert_eq!(truncate_rail_label("快速行动 ≤15m", 8), "快速行…");
        assert_eq!(truncate_rail_label("FocusNow", 8), "FocusNow");
        assert_eq!(truncate_rail_label("VeryLongPerspective", 8), "VeryLon…");
        assert_eq!(truncate_rail_label("   ", 8), "透视");
    }

    // -----------------------------------------------------------------------
    // 2. Completed Archive Bucketing, Scope & Filtering Unit Tests
    // -----------------------------------------------------------------------

    #[test]
    fn completed_archive_buckets_all_five_time_ranges_in_reverse_chronological_order() {
        // Thursday 2026-12-17:
        // - Today:            2026-12-17
        // - Yesterday:        2026-12-16
        // - EarlierThisWeek:  2026-12-14 (Mon) ..= 2026-12-15 (Tue)
        // - EarlierThisMonth: 2026-12-01 ..= 2026-12-13 (Sun)
        // - Historical:       2026-11-xx -> "2026 年 11 月", 2026-03-xx -> "2026 年 03 月"
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let tz = fixed_tz_plus8();

        let id_today_late = Uuid::new_v4();
        let id_today_early = Uuid::new_v4();
        let id_yesterday = Uuid::new_v4();
        let id_week_mon = Uuid::new_v4();
        let id_month_early = Uuid::new_v4();
        let id_nov = Uuid::new_v4();
        let id_mar = Uuid::new_v4();

        let tasks = vec![
            make_task_item(
                id_mar,
                "三月归档任务",
                TaskLifecycleStatus::Completed,
                Some(ts_plus8(2026, 3, 5, 10, 0)),
                ts_plus8(2026, 3, 5, 10, 0),
                None,
                &[],
            ),
            make_task_item(
                id_today_early,
                "今日上午完成",
                TaskLifecycleStatus::Completed,
                Some(ts_plus8(2026, 12, 17, 9, 15)),
                ts_plus8(2026, 12, 17, 9, 15),
                None,
                &[],
            ),
            make_task_item(
                id_nov,
                "十一月归档任务",
                TaskLifecycleStatus::Completed,
                Some(ts_plus8(2026, 11, 29, 20, 30)),
                ts_plus8(2026, 11, 29, 20, 30),
                None,
                &[],
            ),
            make_task_item(
                id_week_mon,
                "本周一完成",
                TaskLifecycleStatus::Completed,
                Some(ts_plus8(2026, 12, 14, 15, 0)),
                ts_plus8(2026, 12, 14, 15, 0),
                None,
                &[],
            ),
            make_task_item(
                id_today_late,
                "今日下午完成",
                TaskLifecycleStatus::Completed,
                Some(ts_plus8(2026, 12, 17, 16, 45)),
                ts_plus8(2026, 12, 17, 16, 45),
                None,
                &[],
            ),
            make_task_item(
                id_month_early,
                "本月初完成",
                TaskLifecycleStatus::Completed,
                Some(ts_plus8(2026, 12, 2, 11, 20)),
                ts_plus8(2026, 12, 2, 11, 20),
                None,
                &[],
            ),
            make_task_item(
                id_yesterday,
                "昨天完成",
                TaskLifecycleStatus::Completed,
                Some(ts_plus8(2026, 12, 16, 19, 0)),
                ts_plus8(2026, 12, 16, 19, 0),
                None,
                &[],
            ),
        ];

        let snap = build_completed_archive_snapshot_in_tz(
            &tasks,
            today,
            CompletedArchiveScope::CompletedOnly,
            "",
            &HashMap::new(),
            &tz,
        );

        assert_eq!(snap.today_completed_count, 2);
        assert_eq!(snap.total_archived_count, 7);
        assert_eq!(snap.matched_count, 7);

        let titles: Vec<&str> = snap.groups.iter().map(|g| g.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "今天",
                "昨天",
                "本周早些时候",
                "本月早些时候",
                "2026 年 11 月",
                "2026 年 03 月",
            ]
        );
        // Within "今天", strictly reverse-chronological (16:45 before 09:15)
        assert_eq!(snap.groups[0].tasks[0].task_id, id_today_late);
        assert_eq!(snap.groups[0].tasks[1].task_id, id_today_early);
        assert_eq!(snap.groups[1].tasks[0].task_id, id_yesterday);
        assert_eq!(snap.groups[2].tasks[0].task_id, id_week_mon);
        assert_eq!(snap.groups[3].tasks[0].task_id, id_month_early);
        assert_eq!(snap.groups[4].tasks[0].task_id, id_nov);
        assert_eq!(snap.groups[5].tasks[0].task_id, id_mar);
    }

    #[test]
    fn completed_archive_handles_cross_month_and_cross_year_boundaries() {
        // Case A: Cross-year boundary — Thursday 2026-01-01
        // Mon 2025-12-29 & Tue 2025-12-30 belong to EarlierThisWeek;
        // Wed 2025-12-31 is Yesterday; Sun 2025-12-28 is "2025 年 12 月".
        let jan1 = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        assert_eq!(
            CompletedBucketKey::classify(NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(), jan1),
            CompletedBucketKey::Today
        );
        assert_eq!(
            CompletedBucketKey::classify(NaiveDate::from_ymd_opt(2025, 12, 31).unwrap(), jan1),
            CompletedBucketKey::Yesterday
        );
        assert_eq!(
            CompletedBucketKey::classify(NaiveDate::from_ymd_opt(2025, 12, 30).unwrap(), jan1),
            CompletedBucketKey::EarlierThisWeek
        );
        assert_eq!(
            CompletedBucketKey::classify(NaiveDate::from_ymd_opt(2025, 12, 29).unwrap(), jan1),
            CompletedBucketKey::EarlierThisWeek
        );
        assert_eq!(
            CompletedBucketKey::classify(NaiveDate::from_ymd_opt(2025, 12, 28).unwrap(), jan1),
            CompletedBucketKey::YearMonth {
                year: 2025,
                month: 12
            }
        );

        // Case B: Monday 2026-12-14 -> EarlierThisWeek is empty; Sunday Dec 13 is Yesterday;
        // Saturday Dec 12 is EarlierThisMonth; Nov 30 is 2026-11.
        let mon = NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
        assert_eq!(
            CompletedBucketKey::classify(NaiveDate::from_ymd_opt(2026, 12, 13).unwrap(), mon),
            CompletedBucketKey::Yesterday
        );
        assert_eq!(
            CompletedBucketKey::classify(NaiveDate::from_ymd_opt(2026, 12, 12).unwrap(), mon),
            CompletedBucketKey::EarlierThisMonth
        );
        assert_eq!(
            CompletedBucketKey::classify(NaiveDate::from_ymd_opt(2026, 11, 30).unwrap(), mon),
            CompletedBucketKey::YearMonth {
                year: 2026,
                month: 11
            }
        );

        // Case C: Cross-month week — Wednesday 2026-12-02 -> Mon Nov 30 is EarlierThisWeek,
        // Sun Nov 29 is 2026-11 (no EarlierThisMonth since Dec 1 is Yesterday).
        let wed_dec2 = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
        assert_eq!(
            CompletedBucketKey::classify(NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(), wed_dec2),
            CompletedBucketKey::Yesterday
        );
        assert_eq!(
            CompletedBucketKey::classify(NaiveDate::from_ymd_opt(2026, 11, 30).unwrap(), wed_dec2),
            CompletedBucketKey::EarlierThisWeek
        );
        assert_eq!(
            CompletedBucketKey::classify(NaiveDate::from_ymd_opt(2026, 11, 29).unwrap(), wed_dec2),
            CompletedBucketKey::YearMonth {
                year: 2026,
                month: 11
            }
        );

        // Verify reverse chronological bucket ordering across years
        let k_2026_01 = CompletedBucketKey::YearMonth {
            year: 2026,
            month: 1,
        };
        let k_2025_12 = CompletedBucketKey::YearMonth {
            year: 2025,
            month: 12,
        };
        assert!(CompletedBucketKey::EarlierThisMonth < k_2026_01);
        assert!(k_2026_01 < k_2025_12);
    }

    #[test]
    fn completed_archive_scope_switching_and_dropped_timestamp_fallback() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        let tz = fixed_tz_plus8();

        let id_active = Uuid::new_v4();
        let id_completed = Uuid::new_v4();
        let id_dropped = Uuid::new_v4();
        let mut dropped_no_ts = make_task_item(
            id_dropped,
            "已放弃旧方案",
            TaskLifecycleStatus::Dropped,
            Some(ts_plus8(2026, 12, 8, 10, 0)),
            ts_plus8(2026, 12, 8, 11, 30),
            Some("架构评审"),
            &["设计"],
        );
        // Verify explicit fallback: when both completed_at and dropped_at are absent, falls back to modified_at.
        let mut fallback_task = dropped_no_ts.task.clone();
        fallback_task.completed_at = None;
        fallback_task.dropped_at = None;
        assert_eq!(
            resolve_closed_timestamp(&fallback_task),
            &fallback_task.modified_at
        );
        // When dropped_at is set on a dropped task (completed_at is None), uses dropped_at.
        assert_eq!(
            resolve_closed_timestamp(&dropped_no_ts.task),
            dropped_no_ts.task.dropped_at.as_ref().unwrap()
        );
        dropped_no_ts.task.note = Some("不再推进".to_string());

        let mut deleted_completed = make_task_item(
            Uuid::new_v4(),
            "已软删完成任务",
            TaskLifecycleStatus::Completed,
            Some(ts_plus8(2026, 12, 8, 15, 0)),
            ts_plus8(2026, 12, 8, 15, 0),
            None,
            &[],
        );
        deleted_completed.task.deleted_at = Some(ts_plus8(2026, 12, 8, 15, 1));

        let tasks = vec![
            make_task_item(
                id_active,
                "仍在进行中",
                TaskLifecycleStatus::Active,
                None,
                ts_plus8(2026, 12, 8, 9, 0),
                None,
                &[],
            ),
            make_task_item(
                id_completed,
                "完成季度复盘",
                TaskLifecycleStatus::Completed,
                Some(ts_plus8(2026, 12, 8, 14, 32)),
                ts_plus8(2026, 12, 8, 14, 32),
                Some("Q4 冲刺"),
                &["复盘"],
            ),
            dropped_no_ts,
            deleted_completed,
        ];

        // CompletedOnly excludes active, dropped, and soft-deleted tasks.
        let only = build_completed_archive_snapshot_in_tz(
            &tasks,
            today,
            CompletedArchiveScope::CompletedOnly,
            "",
            &HashMap::new(),
            &tz,
        );
        assert_eq!(only.today_completed_count, 1);
        assert_eq!(only.total_archived_count, 1);
        assert_eq!(only.groups.len(), 1);
        assert_eq!(only.groups[0].tasks.len(), 1);
        assert_eq!(only.groups[0].tasks[0].task_id, id_completed);

        // CompletedAndDropped includes dropped task and keeps today_completed_count strictly for Completed.
        let with_dropped = build_completed_archive_snapshot_in_tz(
            &tasks,
            today,
            CompletedArchiveScope::CompletedAndDropped,
            "",
            &HashMap::new(),
            &tz,
        );
        assert_eq!(with_dropped.today_completed_count, 1);
        assert_eq!(with_dropped.total_archived_count, 2);
        assert_eq!(with_dropped.groups[0].tasks.len(), 2);
        assert_eq!(with_dropped.groups[0].tasks[0].task_id, id_completed);
        assert_eq!(with_dropped.groups[0].tasks[1].task_id, id_dropped);
    }

    #[test]
    fn completed_archive_keyword_filter_matches_title_note_project_and_tags() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        let tz = fixed_tz_plus8();

        let mut t1 = make_task_item(
            Uuid::new_v4(),
            "整理发布说明",
            TaskLifecycleStatus::Completed,
            Some(ts_plus8(2026, 12, 8, 14, 0)),
            ts_plus8(2026, 12, 8, 14, 0),
            Some("工作 / Fovea v0.3"),
            &["文档", "发布"],
        );
        t1.task.note = Some("包含性能基准数据".to_string());

        let t2 = make_task_item(
            Uuid::new_v4(),
            "采购咖啡豆",
            TaskLifecycleStatus::Completed,
            Some(ts_plus8(2026, 12, 7, 18, 0)),
            ts_plus8(2026, 12, 7, 18, 0),
            Some("个人杂务"),
            &["外出"],
        );

        let tasks = vec![t1.clone(), t2.clone()];

        // Match by project + note multi-token (case-insensitive)
        let by_proj_note = build_completed_archive_snapshot_in_tz(
            &tasks,
            today,
            CompletedArchiveScope::CompletedOnly,
            "fovea 基准",
            &HashMap::new(),
            &tz,
        );
        assert_eq!(by_proj_note.total_archived_count, 2);
        assert_eq!(by_proj_note.matched_count, 1);
        assert_eq!(by_proj_note.groups[0].tasks[0].task_id, t1.task.id);

        // Match by tag
        let by_tag = build_completed_archive_snapshot_in_tz(
            &tasks,
            today,
            CompletedArchiveScope::CompletedOnly,
            "外出",
            &HashMap::new(),
            &tz,
        );
        assert_eq!(by_tag.matched_count, 1);
        assert_eq!(by_tag.groups[0].tasks[0].task_id, t2.task.id);
    }

    #[test]
    fn completed_archive_timestamp_formatting_covers_today_same_year_and_past_year() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        assert_eq!(
            format_archive_timestamp(
                NaiveDate::from_ymd_opt(2026, 12, 8)
                    .unwrap()
                    .and_hms_opt(14, 32, 0)
                    .unwrap(),
                today,
                TaskLifecycleStatus::Completed,
            ),
            "14:32 完成"
        );
        assert_eq!(
            format_archive_timestamp(
                NaiveDate::from_ymd_opt(2026, 12, 8)
                    .unwrap()
                    .and_hms_opt(9, 5, 0)
                    .unwrap(),
                today,
                TaskLifecycleStatus::Dropped,
            ),
            "09:05 放弃"
        );
        assert_eq!(
            format_archive_timestamp(
                NaiveDate::from_ymd_opt(2026, 12, 5)
                    .unwrap()
                    .and_hms_opt(18, 10, 0)
                    .unwrap(),
                today,
                TaskLifecycleStatus::Completed,
            ),
            "12-05 18:10"
        );
        assert_eq!(
            format_archive_timestamp(
                NaiveDate::from_ymd_opt(2025, 12, 31)
                    .unwrap()
                    .and_hms_opt(23, 45, 0)
                    .unwrap(),
                today,
                TaskLifecycleStatus::Completed,
            ),
            "2025-12-31 23:45"
        );
    }

    // -----------------------------------------------------------------------
    // 3. CPUI Offscreen Integration & Performance Tests
    // -----------------------------------------------------------------------

    struct RailAndStarHarness {
        pinned_items: Vec<PinnedRailItemView>,
        active_pinned: Option<PinnedPerspectiveId>,
        archive_active: bool,
        today_completed: usize,
        star_pinned: bool,
        star_target_id: PinnedPerspectiveId,
        rail_actions: Vec<RailExtensionAction>,
        star_toggles: usize,
    }

    impl App for RailAndStarHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let theme = ui.theme();
            let palette = Palette::from_theme(&theme);
            ui.row().fill().bg(palette.stage_bg).children(|ui| {
                ui.column()
                    .w(super::ICON_RAIL_WIDTH)
                    .h_fill()
                    .bg(palette.rail_bg)
                    .py(8)
                    .children(|ui| {
                        let acts = render_rail_extension_section(
                            ui,
                            &palette,
                            &self.pinned_items,
                            self.active_pinned,
                            self.archive_active,
                            self.today_completed,
                            false,
                        );
                        self.rail_actions.extend(acts);
                    });

                ui.column().fill().p(16).children(|ui| {
                    if render_perspective_pin_star_button(
                        ui,
                        &palette,
                        self.star_target_id,
                        "快速行动 ≤15m",
                        self.star_pinned,
                    ) {
                        self.star_pinned = !self.star_pinned;
                        self.star_toggles += 1;
                    }
                });
            });
        }
    }

    #[test]
    fn offscreen_rail_extension_selects_pinned_unpins_on_right_click_and_opens_archive() {
        let custom_id = Uuid::new_v4();
        let mut harness = RailAndStarHarness {
            pinned_items: vec![
                PinnedRailItemView {
                    id: PinnedPerspectiveId::BuiltInToday,
                    title: DOABLE_TODAY_TITLE.to_string(),
                    icon: None,
                    matched_count: 6,
                    custom_accent: None,
                    shortcut_label: Some("Ctrl+8".to_string()),
                },
                PinnedRailItemView {
                    id: PinnedPerspectiveId::Custom(custom_id),
                    title: "快速行动 ≤15m".to_string(),
                    icon: Some("⚡".to_string()),
                    matched_count: 3,
                    custom_accent: Some(PinnedAccentColor::Amber),
                    shortcut_label: Some("Ctrl+9".to_string()),
                },
            ],
            active_pinned: Some(PinnedPerspectiveId::BuiltInToday),
            archive_active: false,
            today_completed: 4,
            star_pinned: false,
            star_target_id: PinnedPerspectiveId::Custom(custom_id),
            rail_actions: Vec::new(),
            star_toggles: 0,
        };

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(420.0, 560.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // Left-click pinned custom perspective
        let custom_bounds =
            find_node_bounds(&ctx, Role::Link, "固定透视：快速行动 ≤15m").expect("pinned tile");
        click_bounds(&mut ctx, &mut target, &mut harness, custom_bounds);
        assert!(
            harness
                .rail_actions
                .contains(&RailExtensionAction::SelectPinnedPerspective(
                    PinnedPerspectiveId::Custom(custom_id)
                ))
        );

        // Right-click pinned custom perspective -> UnpinPerspective
        harness.rail_actions.clear();
        let _ = right_click_bounds(&mut ctx, &mut target, &mut harness, custom_bounds);
        assert!(
            harness
                .rail_actions
                .contains(&RailExtensionAction::UnpinPerspective(
                    PinnedPerspectiveId::Custom(custom_id)
                ))
        );

        // Click bottom "已完成" entry -> OpenCompletedArchive
        harness.rail_actions.clear();
        let archive_bounds =
            find_node_bounds(&ctx, Role::Link, "已完成").expect("completed archive rail entry");
        click_bounds(&mut ctx, &mut target, &mut harness, archive_bounds);
        assert!(
            harness
                .rail_actions
                .contains(&RailExtensionAction::OpenCompletedArchive)
        );

        // Click perspective outline pin star button twice (pin then unpin)
        let star_bounds = find_node_bounds(&ctx, Role::Button, "固定透视到图标轨：快速行动 ≤15m")
            .expect("pin star button");
        click_bounds(&mut ctx, &mut target, &mut harness, star_bounds);
        assert!(harness.star_pinned);
        assert_eq!(harness.star_toggles, 1);

        click_bounds(&mut ctx, &mut target, &mut harness, star_bounds);
        assert!(!harness.star_pinned);
        assert_eq!(harness.star_toggles, 2);
    }

    struct ArchiveStageHarness {
        tasks: Vec<TaskItemView>,
        today: NaiveDate,
        state: CompletedArchiveState,
        selected_task_id: Option<Uuid>,
        actions: Vec<CompletedArchiveAction>,
    }

    impl ArchiveStageHarness {
        fn snapshot(&self) -> CompletedArchiveSnapshot {
            build_completed_archive_snapshot_in_tz(
                &self.tasks,
                self.today,
                self.state.scope,
                &self.state.filter_query,
                &HashMap::new(),
                &fixed_tz_plus8(),
            )
        }
    }

    impl App for ArchiveStageHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let theme = ui.theme();
            let palette = Palette::from_theme(&theme);
            let snap = self.snapshot();
            let emitted = render_completed_archive_stage(
                ui,
                &palette,
                &snap,
                self.selected_task_id,
                &mut self.state,
                None,
            );
            for act in &emitted {
                if let CompletedArchiveAction::SelectTask(id) = act {
                    self.selected_task_id = Some(*id);
                }
            }
            self.actions.extend(emitted);
        }
    }

    #[test]
    fn offscreen_completed_archive_scope_toggle_collapse_and_keyword_filter() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        let tasks = vec![
            make_task_item(
                Uuid::new_v4(),
                "提交架构设计评审",
                TaskLifecycleStatus::Completed,
                Some(ts_plus8(2026, 12, 8, 14, 20)),
                ts_plus8(2026, 12, 8, 14, 20),
                Some("核心重构"),
                &["研发"],
            ),
            make_task_item(
                Uuid::new_v4(),
                "已放弃临时方案",
                TaskLifecycleStatus::Dropped,
                Some(ts_plus8(2026, 12, 8, 11, 0)),
                ts_plus8(2026, 12, 8, 11, 0),
                Some("实验项目"),
                &["调研"],
            ),
            make_task_item(
                Uuid::new_v4(),
                "核对昨日发布日志",
                TaskLifecycleStatus::Completed,
                Some(ts_plus8(2026, 12, 7, 19, 10)),
                ts_plus8(2026, 12, 7, 19, 10),
                Some("发布管理"),
                &["运维"],
            ),
        ];

        let mut harness = ArchiveStageHarness {
            tasks,
            today,
            state: CompletedArchiveState::new(),
            selected_task_id: None,
            actions: Vec::new(),
        };

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(980.0, 680.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        assert!(has_text(&ctx, "提交架构设计评审"));
        assert!(has_text(&ctx, "核对昨日发布日志"));
        assert!(
            !has_text(&ctx, "已放弃临时方案"),
            "default scope must hide dropped tasks"
        );

        // Switch scope to "含已放弃"
        let dropped_scope =
            find_node_bounds(&ctx, Role::Button, "归档范围：含已放弃").expect("scope pill");
        click_bounds(&mut ctx, &mut target, &mut harness, dropped_scope);
        assert!(
            harness
                .actions
                .contains(&CompletedArchiveAction::ScopeChanged(
                    CompletedArchiveScope::CompletedAndDropped
                ))
        );
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(has_text(&ctx, "已放弃临时方案"));

        // Collapse "今天" group header
        harness.actions.clear();
        let today_chev = find_node_bounds(&ctx, Role::Button, "折叠或展开归档分组：今天")
            .expect("today chevron");
        click_bounds(&mut ctx, &mut target, &mut harness, today_chev);
        assert!(
            harness
                .actions
                .contains(&CompletedArchiveAction::ToggleGroupCollapsed(
                    "completed:today".to_string()
                ))
        );
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(!has_text(&ctx, "提交架构设计评审"));
        assert!(has_text(&ctx, "核对昨日发布日志"));

        // Expand all -> both reappear
        let expand_all =
            find_node_bounds(&ctx, Role::Button, "展开全部归档分组").expect("expand all");
        click_bounds(&mut ctx, &mut target, &mut harness, expand_all);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(has_text(&ctx, "提交架构设计评审"));

        // Apply keyword filter matching only "发布日志"
        harness.state.filter_query = "运维".to_string();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(!has_text(&ctx, "提交架构设计评审"));
        assert!(has_text(&ctx, "核对昨日发布日志"));
    }

    #[test]
    fn offscreen_completed_archive_emits_reopen_select_and_right_click_context_menu() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        let task_id = Uuid::new_v4();
        let mut t = make_task_item(
            task_id,
            "完成离线归档验收",
            TaskLifecycleStatus::Completed,
            Some(ts_plus8(2026, 12, 8, 15, 40)),
            ts_plus8(2026, 12, 8, 15, 40),
            Some("Fovea 收尾"),
            &["验收", "P2"],
        );
        t.task.note = Some("全部 14 项测试通过".to_string());

        let mut harness = ArchiveStageHarness {
            tasks: vec![t],
            today,
            state: CompletedArchiveState::new(),
            selected_task_id: None,
            actions: Vec::new(),
        };

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(960.0, 640.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // 1. Click status circle -> ReopenTask(task_id)
        let circle = find_node_bounds(&ctx, Role::CheckBox, "完成状态：完成离线归档验收")
            .expect("status circle");
        click_bounds(&mut ctx, &mut target, &mut harness, circle);
        assert!(
            harness
                .actions
                .contains(&CompletedArchiveAction::ReopenTask(task_id))
        );

        // 2. Click row title -> SelectTask(task_id) and reveals note preview
        harness.actions.clear();
        let title_bounds = find_text_bounds(&ctx, "完成离线归档验收").expect("title bounds");
        click_bounds(&mut ctx, &mut target, &mut harness, title_bounds);
        assert!(
            harness
                .actions
                .contains(&CompletedArchiveAction::SelectTask(task_id))
        );
        assert_eq!(harness.selected_task_id, Some(task_id));
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(has_text(&ctx, "全部 14 项测试通过"));

        // 3. Right-click row -> OpenContextMenu { task_id, point }
        harness.actions.clear();
        let sel_title = find_text_bounds(&ctx, "完成离线归档验收").expect("selected title bounds");
        let pt = right_click_bounds(&mut ctx, &mut target, &mut harness, sel_title);
        assert!(
            harness.actions.iter().any(|act| matches!(
                act,
                CompletedArchiveAction::OpenContextMenu {
                    task_id: tid,
                    point,
                } if *tid == task_id
                    && (point.x - pt.x).abs() < 1.0
                    && (point.y - pt.y).abs() < 1.0
            )),
            "expected OpenContextMenu at {pt:?}, got {:?}",
            harness.actions
        );
    }

    #[test]
    fn offscreen_completed_archive_virtualizes_5000_records_with_scroll_and_collapse() {
        const TOTAL: usize = 5_000;
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut tasks = Vec::with_capacity(TOTAL);

        // Distribute 5,000 completed tasks across 5 time buckets (1,000 each):
        // Today (Dec 17), Yesterday (Dec 16), EarlierThisWeek (Dec 14),
        // EarlierThisMonth (Dec 5), and 2026 年 11 月 (Nov 20).
        let bucket_dates = [
            (2026, 12, 17),
            (2026, 12, 16),
            (2026, 12, 14),
            (2026, 12, 5),
            (2026, 11, 20),
        ];
        for i in 0..TOTAL {
            let b = i / 1_000;
            let in_bucket = i % 1_000;
            let (y, m, d) = bucket_dates[b];
            let hh = ((in_bucket / 60) % 24) as u32;
            let mm = (in_bucket % 60) as u32;
            let ts = ts_plus8(y, m, d, hh, mm);
            tasks.push(make_task_item(
                Uuid::new_v4(),
                &format!("归档历史任务 #{i:04}"),
                TaskLifecycleStatus::Completed,
                Some(ts.clone()),
                ts,
                Some("海量历史项目"),
                &["归档"],
            ));
        }

        // Pre-build snapshot once so 5,000-item frame test measures pure virtualization speed cleanly.
        let snapshot = build_completed_archive_snapshot_in_tz(
            &tasks,
            today,
            CompletedArchiveScope::CompletedOnly,
            "",
            &HashMap::new(),
            &fixed_tz_plus8(),
        );
        assert_eq!(snapshot.groups.len(), 5);
        assert_eq!(snapshot.total_archived_count, TOTAL);

        // Verify virtual slice math independently
        let slice = compute_archive_virtual_slice(
            &snapshot.groups,
            &HashSet::new(),
            None,
            0.0,
            600.0,
            38.0,
            58.0,
            96.0,
            6,
        );
        assert_eq!(slice.total_rows, TOTAL + 5);
        assert!(slice.end_idx - slice.start_idx <= 30);

        struct StaticArchiveHarness {
            snapshot: CompletedArchiveSnapshot,
            state: CompletedArchiveState,
            selected: Option<Uuid>,
            actions: Vec<CompletedArchiveAction>,
        }
        impl App for StaticArchiveHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let theme = ui.theme();
                let palette = Palette::from_theme(&theme);
                self.actions.extend(render_completed_archive_stage(
                    ui,
                    &palette,
                    &self.snapshot,
                    self.selected,
                    &mut self.state,
                    None,
                ));
            }
        }

        let mut harness = StaticArchiveHarness {
            snapshot,
            state: CompletedArchiveState::new(),
            selected: None,
            actions: Vec::new(),
        };
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(980.0, 680.0, 1.0).unwrap();

        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        assert_eq!(harness.state.last_total_rows(), TOTAL + 5);
        assert!(
            harness.state.last_rendered_rows() <= 36,
            "virtualized rendered rows must stay bounded, got {}",
            harness.state.last_rendered_rows()
        );
        let initial_nodes = ctx.accessibility().nodes.len();
        assert!(
            initial_nodes < 350,
            "5,000 archived items must stay under 350 AccessKit nodes, got {initial_nodes}"
        );
        assert!(has_text(&ctx, "今天"));

        // Wheel-scroll past the first 1,000 tasks into "昨天"
        let vp = harness.state.viewport_rect();
        ctx.input.pointer = Some((vp.x + vp.w * 0.5, vp.y + vp.h * 0.5));
        ctx.input.scroll = harness.state.unselected_row_h * 1_000.0 + harness.state.header_slot_h;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        ctx.input.scroll = 0.0;
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        let scrolled_range = harness.state.last_rendered_range();
        assert!(
            scrolled_range.start > 500,
            "scrolling must advance virtual window past row 500, got {scrolled_range:?}"
        );
        assert!(ctx.accessibility().nodes.len() < 350);
        assert!(
            find_node_bounds(&ctx, Role::Button, "折叠或展开归档分组：昨天").is_some(),
            "Yesterday group header should be visible after scrolling"
        );

        // Collapse "今天" directly and verify total virtual row count drops by 1,000
        harness.state.toggle_group_collapsed("completed:today");
        harness.state.reset_scroll();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert_eq!(harness.state.last_total_rows(), TOTAL + 5 - 1_000);
    }

    #[test]
    fn offscreen_light_dark_150_dpi_and_30_frame_steady_state_no_repaint() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        let custom_id = Uuid::new_v4();
        let tasks = vec![
            make_task_item(
                Uuid::new_v4(),
                "稳态测试今日完成项",
                TaskLifecycleStatus::Completed,
                Some(ts_plus8(2026, 12, 8, 13, 10)),
                ts_plus8(2026, 12, 8, 13, 10),
                Some("核心项目"),
                &["焦点", "快速"],
            ),
            make_task_item(
                Uuid::new_v4(),
                "稳态测试历史完成项",
                TaskLifecycleStatus::Completed,
                Some(ts_plus8(2026, 10, 15, 17, 45)),
                ts_plus8(2026, 10, 15, 17, 45),
                Some("历史项目"),
                &["里程碑"],
            ),
        ];
        let snapshot = build_completed_archive_snapshot_in_tz(
            &tasks,
            today,
            CompletedArchiveScope::CompletedOnly,
            "",
            &HashMap::new(),
            &fixed_tz_plus8(),
        );
        let pinned_items = vec![
            PinnedRailItemView {
                id: PinnedPerspectiveId::BuiltInToday,
                title: DOABLE_TODAY_TITLE.to_string(),
                icon: None,
                matched_count: 5,
                custom_accent: None,
                shortcut_label: Some("Ctrl+8".to_string()),
            },
            PinnedRailItemView {
                id: PinnedPerspectiveId::Custom(custom_id),
                title: "等待回复".to_string(),
                icon: None,
                matched_count: 2,
                custom_accent: Some(PinnedAccentColor::RosePurple),
                shortcut_label: Some("Ctrl+9".to_string()),
            },
        ];

        struct CombinedHarness {
            pinned_items: Vec<PinnedRailItemView>,
            snapshot: CompletedArchiveSnapshot,
            state: CompletedArchiveState,
            selected: Option<Uuid>,
        }
        impl App for CombinedHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let theme = ui.theme();
                let palette = Palette::from_theme(&theme);
                ui.row().fill().bg(palette.stage_bg).children(|ui| {
                    ui.column()
                        .w(super::ICON_RAIL_WIDTH)
                        .h_fill()
                        .bg(palette.rail_bg)
                        .py(8)
                        .children(|ui| {
                            let _ = render_rail_extension_section(
                                ui,
                                &palette,
                                &self.pinned_items,
                                None,
                                true,
                                self.snapshot.today_completed_count,
                                false,
                            );
                        });
                    ui.container(
                        cpui::Style::default()
                            .w(1)
                            .h_fill()
                            .bg(palette.rail_divider),
                    );
                    let _ = render_completed_archive_stage(
                        ui,
                        &palette,
                        &self.snapshot,
                        self.selected,
                        &mut self.state,
                        None,
                    );
                });
            }
        }

        for (name, theme) in [("light", Theme::light()), ("dark", Theme::dark())] {
            let mut harness = CombinedHarness {
                pinned_items: pinned_items.clone(),
                snapshot: snapshot.clone(),
                state: CompletedArchiveState::new(),
                selected: Some(tasks[0].task.id),
            };
            let mut ctx = headless_context(theme);
            // 150% DPI scale factor
            let mut target = Offscreen::new(1080.0, 720.0, 1.5).unwrap();

            // Warm up 3 frames for initial layout measurement convergence.
            for _ in 0..3 {
                let _ = ctx.frame(&mut target, &mut harness);
            }

            assert!(has_text(&ctx, "已完成"), "{name}: expected archive heading");
            assert!(
                has_text(&ctx, "稳态测试今日完成项"),
                "{name}: expected today's completed task"
            );
            assert!(
                has_text(&ctx, "2026 年 10 月"),
                "{name}: expected historical month group"
            );
            let archive_tile = find_node_bounds(&ctx, Role::Link, "已完成")
                .expect("completed archive rail tile bounds");
            assert!(
                archive_tile.x0 >= 0.0 && archive_tile.x1 <= super::ICON_RAIL_WIDTH as f64 + 1.0,
                "{name}: rail tile {archive_tile:?} must stay within narrow rail bounds at 150% DPI"
            );

            // 30 consecutive idle frames must report `repaint == false` (0% idle CPU).
            for frame_idx in 0..30 {
                let out = ctx.frame(&mut target, &mut harness);
                assert!(
                    !out.repaint,
                    "{name} theme at 150% DPI requested idle repaint on steady-state frame {frame_idx}"
                );
            }
        }
    }

    // -----------------------------------------------------------------------
    // OPT-23 / OPT-24: Archive Multi-Select & Inline Note Expand / URL Pills
    // -----------------------------------------------------------------------

    fn make_closed_task(
        title: &str,
        status: TaskLifecycleStatus,
        closed_rfc3339: &str,
        project_title: Option<&str>,
        tags: &[&str],
        note: Option<&str>,
    ) -> TaskItemView {
        let ts = UtcTimestamp::parse(closed_rfc3339).expect("valid rfc3339");
        let mut item = make_task_item(
            Uuid::new_v4(),
            title,
            status,
            Some(ts.clone()),
            ts,
            project_title,
            tags,
        );
        item.task.note = note.map(str::to_string);
        item
    }

    #[test]
    fn visible_archive_task_ids_respects_group_collapse_and_order() {
        use super::{CompletedBucketKey, visible_archive_task_ids};

        let today = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        let tasks = vec![
            make_closed_task(
                "今天归档 A",
                TaskLifecycleStatus::Completed,
                "2026-12-08T10:00:00.000Z",
                None,
                &[],
                None,
            ),
            make_closed_task(
                "昨天归档 B",
                TaskLifecycleStatus::Completed,
                "2026-12-07T15:00:00.000Z",
                None,
                &[],
                None,
            ),
        ];
        let snap = build_completed_archive_snapshot_in_tz(
            &tasks,
            today,
            CompletedArchiveScope::CompletedOnly,
            "",
            &HashMap::new(),
            &Utc,
        );
        let mut state = CompletedArchiveState::new();
        let all_ids = visible_archive_task_ids(&snap, &state);
        assert_eq!(all_ids, vec![tasks[0].task.id, tasks[1].task.id]);

        state.toggle_group_collapsed(&CompletedBucketKey::Today.group_id());
        let after_collapse = visible_archive_task_ids(&snap, &state);
        assert_eq!(after_collapse, vec![tasks[1].task.id]);
    }

    #[test]
    fn offscreen_archive_ctrl_and_shift_multi_select_modifiers_and_highlight() {
        use crate::multi_select::{ClickModifiers, MultiSelectState};
        use crate::note_links::ExpandedNotesState;

        use super::{
            CompletedArchiveStageAction, render_completed_archive_stage_with_options,
            visible_archive_task_ids,
        };

        let today = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        let tasks = vec![
            make_closed_task(
                "归档多选任务一",
                TaskLifecycleStatus::Completed,
                "2026-12-08T14:00:00.000Z",
                Some("核心项目"),
                &["文档"],
                None,
            ),
            make_closed_task(
                "归档多选任务二",
                TaskLifecycleStatus::Completed,
                "2026-12-08T12:00:00.000Z",
                Some("核心项目"),
                &[],
                None,
            ),
            make_closed_task(
                "归档多选任务三",
                TaskLifecycleStatus::Completed,
                "2026-12-08T10:00:00.000Z",
                Some("核心项目"),
                &[],
                None,
            ),
        ];
        let (id0, id1, id2) = (tasks[0].task.id, tasks[1].task.id, tasks[2].task.id);
        let snapshot = build_completed_archive_snapshot_in_tz(
            &tasks,
            today,
            CompletedArchiveScope::CompletedOnly,
            "",
            &HashMap::new(),
            &Utc,
        );

        struct ArchiveMultiSelectHarness {
            snapshot: CompletedArchiveSnapshot,
            state: CompletedArchiveState,
            multi: MultiSelectState,
            expanded_notes: ExpandedNotesState,
            actions: Vec<CompletedArchiveStageAction>,
        }

        impl App for ArchiveMultiSelectHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let palette = Palette::from_theme(&ui.theme());
                let emitted = render_completed_archive_stage_with_options(
                    ui,
                    &palette,
                    &self.snapshot,
                    self.multi.primary_id(),
                    self.multi.selected_set(),
                    Some(&mut self.expanded_notes),
                    &mut self.state,
                    None,
                );
                let visible = visible_archive_task_ids(&self.snapshot, &self.state);
                for act in emitted {
                    if let CompletedArchiveStageAction::SelectTask { task_id, modifiers } = act {
                        self.multi.handle_click(task_id, &visible, modifiers);
                    }
                    self.actions.push(act);
                }
            }
        }

        let click_text_with_mods = |ctx: &mut Context,
                                    target: &mut Offscreen,
                                    app: &mut ArchiveMultiSelectHarness,
                                    text: &str,
                                    command: bool,
                                    shift: bool| {
            let tree = ctx.accessibility();
            let bounds = tree
                .nodes
                .iter()
                .find(|(_, n)| n.value() == Some(text))
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| panic!("expected archive text '{text}'"));
            let pt = (
                ((bounds.x0 + bounds.x1) / 2.0) as f32,
                ((bounds.y0 + bounds.y1) / 2.0) as f32,
            );
            ctx.input.command = command;
            ctx.input.shift = shift;
            ctx.input.pointer = Some(pt);
            ctx.input.pressed = true;
            ctx.input.down = true;
            assert!(ctx.frame(target, app).drawn);
            ctx.input.pressed = false;
            ctx.input.released = true;
            ctx.input.down = false;
            assert!(ctx.frame(target, app).drawn);
            ctx.input.released = false;
            ctx.input.command = false;
            ctx.input.shift = false;
            ctx.input.pointer = None;
            assert!(ctx.frame(target, app).drawn);
        };

        let mut app = ArchiveMultiSelectHarness {
            snapshot,
            state: CompletedArchiveState::new(),
            multi: MultiSelectState::new(),
            expanded_notes: ExpandedNotesState::new(),
            actions: Vec::new(),
        };
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(920.0, 560.0, 1.0).unwrap();
        for _ in 0..3 {
            assert!(ctx.frame(&mut target, &mut app).drawn);
        }

        // Plain click row 0
        click_text_with_mods(
            &mut ctx,
            &mut target,
            &mut app,
            "归档多选任务一",
            false,
            false,
        );
        assert_eq!(app.multi.selected_ids(), &[id0]);
        assert!(matches!(
            app.actions.last(),
            Some(CompletedArchiveStageAction::SelectTask {
                task_id,
                modifiers,
            }) if *task_id == id0 && *modifiers == ClickModifiers::plain()
        ));

        // Ctrl+Click row 2 -> discrete multi-select {id0, id2}
        click_text_with_mods(
            &mut ctx,
            &mut target,
            &mut app,
            "归档多选任务三",
            true,
            false,
        );
        assert_eq!(app.multi.len(), 2);
        assert!(app.multi.is_selected(id0) && app.multi.is_selected(id2));
        assert!(matches!(
            app.actions.last(),
            Some(CompletedArchiveStageAction::SelectTask {
                task_id,
                modifiers,
            }) if *task_id == id2 && *modifiers == ClickModifiers::ctrl()
        ));

        // Plain click row 0 then Shift+Click row 2 -> contiguous range {id0, id1, id2}
        click_text_with_mods(
            &mut ctx,
            &mut target,
            &mut app,
            "归档多选任务一",
            false,
            false,
        );
        click_text_with_mods(
            &mut ctx,
            &mut target,
            &mut app,
            "归档多选任务三",
            false,
            true,
        );
        assert_eq!(app.multi.len(), 3);
        assert!(
            app.multi.is_selected(id0) && app.multi.is_selected(id1) && app.multi.is_selected(id2)
        );
        assert!(matches!(
            app.actions.last(),
            Some(CompletedArchiveStageAction::SelectTask {
                task_id,
                modifiers,
            }) if *task_id == id2 && *modifiers == ClickModifiers::shift()
        ));
    }

    #[test]
    fn offscreen_archive_note_expand_toggle_and_url_pill_click() {
        use crate::note_links::ExpandedNotesState;

        use super::{CompletedArchiveStageAction, render_completed_archive_stage_with_options};

        let today = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        let note_body = "第一行会议纪要摘要\n第二行参考文档：https://www.omnigroup.com/omnifocus/";
        let tasks = vec![make_closed_task(
            "带链接的已完成任务",
            TaskLifecycleStatus::Completed,
            "2026-12-08T11:30:00.000Z",
            Some("产品调研"),
            &["参考"],
            Some(note_body),
        )];
        let task_id = tasks[0].task.id;
        let snapshot = build_completed_archive_snapshot_in_tz(
            &tasks,
            today,
            CompletedArchiveScope::CompletedOnly,
            "",
            &HashMap::new(),
            &Utc,
        );

        struct ArchiveNoteHarness {
            snapshot: CompletedArchiveSnapshot,
            state: CompletedArchiveState,
            selected_set: HashSet<Uuid>,
            expanded_notes: ExpandedNotesState,
            actions: Vec<CompletedArchiveStageAction>,
        }

        impl App for ArchiveNoteHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let palette = Palette::from_theme(&ui.theme());
                let emitted = render_completed_archive_stage_with_options(
                    ui,
                    &palette,
                    &self.snapshot,
                    None,
                    &self.selected_set,
                    Some(&mut self.expanded_notes),
                    &mut self.state,
                    None,
                );
                self.actions.extend(emitted);
            }
        }

        let mut app = ArchiveNoteHarness {
            snapshot,
            state: CompletedArchiveState::new(),
            selected_set: HashSet::new(),
            expanded_notes: ExpandedNotesState::new(),
            actions: Vec::new(),
        };
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(920.0, 560.0, 1.0).unwrap();
        for _ in 0..3 {
            assert!(ctx.frame(&mut target, &mut app).drawn);
        }

        // Click note indicator icon button to expand inline multiline note reading card
        let toggle_bounds = find_node_bounds(&ctx, Role::Button, "展开行内备注")
            .expect("archive row with note must render expand note icon button");
        click_bounds(&mut ctx, &mut target, &mut app, toggle_bounds);
        assert!(app.expanded_notes.is_expanded(task_id));
        assert!(
            app.actions
                .contains(&CompletedArchiveStageAction::ToggleNoteExpanded(task_id))
        );
        assert!(
            !app.actions
                .iter()
                .any(|a| matches!(a, CompletedArchiveStageAction::SelectTask { .. })),
            "clicking note expand button must not bubble row selection"
        );
        assert!(has_text(&ctx, "第一行会议纪要摘要"));

        // Click the rendered URL hyperlink capsule inside the expanded note card
        let link_bounds = {
            let tree = ctx.accessibility();
            tree.nodes
                .iter()
                .find(|(_, n)| {
                    n.role() == Role::Link
                        && n.value() == Some("https://www.omnigroup.com/omnifocus/")
                })
                .and_then(|(_, n)| n.bounds())
                .expect("expected clickable URL pill inside expanded archive note card")
        };
        click_bounds(&mut ctx, &mut target, &mut app, link_bounds);
        assert!(
            app.actions
                .contains(&CompletedArchiveStageAction::OpenNoteUrl {
                    task_id,
                    url: "https://www.omnigroup.com/omnifocus/".to_string(),
                })
        );

        // Click「收起」button to collapse the inline note card
        let collapse_bounds =
            find_node_bounds(&ctx, Role::Button, "收起备注").expect("collapse button");
        click_bounds(&mut ctx, &mut target, &mut app, collapse_bounds);
        assert!(!app.expanded_notes.is_expanded(task_id));
    }

    #[test]
    fn offscreen_archive_multi_select_and_expanded_note_150_dpi_light_dark_steady_state() {
        use crate::note_links::ExpandedNotesState;

        use super::render_completed_archive_stage_with_options;

        let today = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        let tasks = vec![
            make_closed_task(
                "150% DPI 归档多选项 A",
                TaskLifecycleStatus::Completed,
                "2026-12-08T15:00:00.000Z",
                Some("稳态工程"),
                &["验证"],
                Some("多行备注首行\n参考：https://example.com/archive"),
            ),
            make_closed_task(
                "150% DPI 归档多选项 B",
                TaskLifecycleStatus::Completed,
                "2026-12-08T13:00:00.000Z",
                Some("稳态工程"),
                &[],
                None,
            ),
        ];
        let mut selected_set = HashSet::new();
        selected_set.insert(tasks[0].task.id);
        selected_set.insert(tasks[1].task.id);
        let mut expanded_notes = ExpandedNotesState::new();
        expanded_notes.expand(tasks[0].task.id);

        let snapshot = build_completed_archive_snapshot_in_tz(
            &tasks,
            today,
            CompletedArchiveScope::CompletedOnly,
            "",
            &HashMap::new(),
            &Utc,
        );

        struct SteadyArchiveHarness {
            snapshot: CompletedArchiveSnapshot,
            primary: Option<Uuid>,
            selected_set: HashSet<Uuid>,
            expanded_notes: ExpandedNotesState,
            state: CompletedArchiveState,
        }

        impl App for SteadyArchiveHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let palette = Palette::from_theme(&ui.theme());
                let _ = render_completed_archive_stage_with_options(
                    ui,
                    &palette,
                    &self.snapshot,
                    self.primary,
                    &self.selected_set,
                    Some(&mut self.expanded_notes),
                    &mut self.state,
                    None,
                );
            }
        }

        for (theme_name, theme) in [("light", Theme::light()), ("dark", Theme::dark())] {
            let mut app = SteadyArchiveHarness {
                snapshot: snapshot.clone(),
                primary: Some(tasks[0].task.id),
                selected_set: selected_set.clone(),
                expanded_notes: expanded_notes.clone(),
                state: CompletedArchiveState::new(),
            };
            let mut ctx = headless_context(theme);
            let mut target = Offscreen::new(1020.0, 680.0, 1.5).unwrap();
            for _ in 0..4 {
                assert!(ctx.frame(&mut target, &mut app).drawn);
            }
            assert!(has_text(&ctx, "150% DPI 归档多选项 A"));
            assert!(has_text(&ctx, "多行备注首行"));

            for frame_idx in 0..30 {
                let out = ctx.frame(&mut target, &mut app);
                assert!(
                    !out.repaint,
                    "{theme_name} 150% DPI archive multi-select+note steady-state frame #{frame_idx} must keep repaint == false"
                );
            }
        }
    }
}
