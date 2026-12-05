//! Smooth CPUI-native fade-and-expand entrance transitions for newly created items.
//!
//! Only newly created tasks, projects, folders, and tags register with [`AppearTracker`];
//! pre-existing startup records, view switches, and search results bypass CPUI's animation table
//! completely (`progress == 1.0`) so idle frames perform zero repaints and zero allocations.

use std::collections::HashMap;
use std::time::Duration;

use cpui::{Motion, Ui};
use uuid::Uuid;

/// Duration (in seconds) of the entrance transition for newly created items (`220 ms`).
pub const APPEAR_DURATION_SECS: f32 = 0.22;

/// Maximum elapsed frame-clock time a `Pending` entrance entry may wait before expiring when its
/// target pane or virtualized row is not rendered (e.g., hidden sidebar or scrolled off-screen).
const PENDING_TIME_TTL: Duration = Duration::from_millis(250);

/// Smooth standard deceleration curve (`cubic-bezier(0.2, 0.0, 0.0, 1.0)`) for newly created items.
pub fn appear_motion() -> Motion {
    Motion::new(APPEAR_DURATION_SECS).cubic_bezier(0.2, 0.0, 0.0, 1.0)
}

/// Identifies a newly created domain entity eligible for an entrance transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppearEntity {
    Task(Uuid),
    Project(Uuid),
    Folder(Uuid),
    Tag(Uuid),
    Perspective(Uuid),
}

/// Geometry profile describing how a newly created row expands and glides into place.
#[derive(Debug, Clone, Copy)]
pub struct AppearSpec {
    /// Compact starting height (logical px) at `progress == 0.0`.
    pub min_h: f32,
    /// Fallback full height (logical px) before CPUI measures the rendered row.
    pub estimated_h: f32,
    /// Subtle upward float distance (logical px) settling smoothly to `0.0`.
    pub slide_px: f32,
    /// Compact starting vertical padding (logical px) at `progress == 0.0`.
    pub py_min: f32,
    /// Resting vertical padding (logical px) at `progress == 1.0`.
    pub py_full: f32,
    /// Compact starting internal gap (logical px) at `progress == 0.0`.
    pub gap_min: f32,
    /// Resting internal gap (logical px) at `progress == 1.0`.
    pub gap_full: f32,
    /// Number of internal vertical gaps contributing to the row's measured height.
    pub gap_count: u8,
    /// Variant discriminant (e.g. selected vs. unselected task card) so cached natural heights
    /// invalidate cleanly if the row's layout switches mid-animation.
    pub variant: u8,
}

impl AppearSpec {
    /// Selected task card (3 internal rows: title, inline metadata, note preview).
    pub const TASK_SELECTED: Self = Self {
        min_h: 22.0,
        estimated_h: 84.0,
        slide_px: 5.0,
        py_min: 2.0,
        py_full: 10.0,
        gap_min: 1.0,
        gap_full: 5.0,
        gap_count: 2,
        variant: 1,
    };

    /// Compact unselected single-line task row.
    pub const TASK_UNSELECTED: Self = Self {
        min_h: 20.0,
        estimated_h: 42.0,
        slide_px: 4.0,
        py_min: 2.0,
        py_full: 9.0,
        gap_min: 0.0,
        gap_full: 0.0,
        gap_count: 0,
        variant: 0,
    };

    /// Compact secondary-outline row used for folders, projects, and tags.
    pub const OUTLINE_ROW: Self = Self {
        min_h: 14.0,
        estimated_h: 28.0,
        slide_px: 3.0,
        py_min: 0.0,
        py_full: 5.0,
        gap_min: 0.0,
        gap_full: 0.0,
        gap_count: 0,
        variant: 0,
    };
}

/// Per-frame animated style values passed into an item's row builder.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AppearLayout {
    pub animating: bool,
    pub opacity: f32,
    pub reveal_max_h: Option<f32>,
    pub offset_y: f32,
    pub py: f32,
    pub gap: f32,
}

impl AppearLayout {
    /// Computes clamped, panic-free animation metrics for `progress ∈ [0.0, 1.0]`.
    pub fn compute(progress: f32, measured_full_h: Option<f32>, spec: AppearSpec) -> Self {
        let t = if progress.is_finite() {
            progress.clamp(0.0, 1.0)
        } else {
            1.0
        };
        if t >= 1.0 {
            return Self {
                animating: false,
                opacity: 1.0,
                reveal_max_h: None,
                offset_y: 0.0,
                py: spec.py_full,
                gap: spec.gap_full,
            };
        }

        let full_h = measured_full_h
            .filter(|h| h.is_finite() && *h > 0.0)
            .unwrap_or(spec.estimated_h)
            .max(1.0);
        let start_h = spec.min_h.min(full_h).max(1.0);
        let reveal_h = (start_h + (full_h - start_h) * t).max(1.0);
        let offset_y = (1.0 - t) * spec.slide_px.max(0.0);
        let py = (spec.py_min + (spec.py_full - spec.py_min) * t).max(0.0);
        let gap = (spec.gap_min + (spec.gap_full - spec.gap_min) * t).max(0.0);

        Self {
            animating: true,
            opacity: t,
            reveal_max_h: Some(reveal_h),
            offset_y,
            py,
            gap,
        }
    }

    /// Reconstructs the settled (`progress == 1.0`) height from a row measured during animation.
    pub fn settled_height_from(self, measured_row_h: f32, spec: AppearSpec) -> f32 {
        let extra_py = (spec.py_full - self.py).max(0.0) * 2.0;
        let extra_gap = (spec.gap_full - self.gap).max(0.0) * f32::from(spec.gap_count);
        (measured_row_h + extra_py + extra_gap).max(1.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppearPhase {
    /// Newly created and waiting for its first build pass to seed `0.0 -> 1.0` in CPUI.
    Pending,
    /// Actively transitioning from `0.0` toward `1.0` via `Ui::animate_with`.
    Animating,
}

#[derive(Debug, Clone, Copy)]
struct AppearEntry {
    phase: AppearPhase,
    created_at: Duration,
    last_seen_pass: u64,
    last_progress: f32,
}

/// Tracks newly created entities currently playing their CPUI entrance transition.
#[derive(Debug, Default)]
pub struct AppearTracker {
    entries: HashMap<AppearEntity, AppearEntry>,
    pass_seq: u64,
    now_elapsed: Duration,
}

impl AppearTracker {
    /// Advances the internal render-pass generation counter and synchronizes with CPUI's frame
    /// clock (`ui.elapsed()`) at the start of [`cpui::App::ui`].
    ///
    /// Immediately prunes any `Pending` entries whose age exceeds [`PENDING_TIME_TTL`] so stale
    /// items never replay their entrance transition when a hidden pane reopens or a virtualized
    /// row scrolls back into view after idle time.
    pub fn begin_pass(&mut self, now_elapsed: Duration) {
        self.pass_seq = self.pass_seq.wrapping_add(1);
        self.now_elapsed = now_elapsed;
        self.entries.retain(|_, entry| match entry.phase {
            AppearPhase::Pending => {
                now_elapsed.saturating_sub(entry.created_at) <= PENDING_TIME_TTL
            }
            AppearPhase::Animating => true,
        });
    }

    /// Prunes animating entries that left the rendered tree and any expired pending entries.
    pub fn end_pass(&mut self) {
        let pass = self.pass_seq;
        let now = self.now_elapsed;
        self.entries.retain(|_, entry| match entry.phase {
            AppearPhase::Pending => now.saturating_sub(entry.created_at) <= PENDING_TIME_TTL,
            AppearPhase::Animating => entry.last_seen_pass == pass,
        });
    }

    /// Marks `entity` as newly created so its first rendered frame animates smoothly from `0.0`
    /// to `1.0`.
    pub fn mark_new(&mut self, entity: AppearEntity) {
        self.entries.insert(
            entity,
            AppearEntry {
                phase: AppearPhase::Pending,
                created_at: self.now_elapsed,
                last_seen_pass: self.pass_seq,
                last_progress: 0.0,
            },
        );
    }

    /// Removes `entity` from the tracker (e.g., on soft delete).
    pub fn remove(&mut self, entity: AppearEntity) {
        self.entries.remove(&entity);
    }

    /// Clears all tracked entrance transitions (e.g., when switching built-in views).
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Clears only task entrance transitions while preserving outline-sidebar animations.
    pub fn clear_tasks(&mut self) {
        self.entries
            .retain(|entity, _| !matches!(entity, AppearEntity::Task(_)));
    }

    /// Drives and returns the current entrance progress `t ∈ [0.0, 1.0]` for `entity`.
    ///
    /// Must be called inside the entity's stable `ui.key(...)` scope. Existing entities not
    /// present in the tracker immediately return `1.0` without touching CPUI's animation map.
    pub fn progress(&mut self, ui: &mut Ui<'_>, entity: AppearEntity) -> f32 {
        let Some(entry) = self.entries.get_mut(&entity) else {
            return 1.0;
        };
        entry.last_seen_pass = self.pass_seq;
        let motion = appear_motion();
        if entry.phase == AppearPhase::Pending {
            // Seed CPUI's transition at 0.0 on the item's very first rendered pass before
            // targeting 1.0 on the same pass so CPUI starts smoothly from 0.0.
            let _ = ui.animate_with("appear", 0.0, motion);
            entry.phase = AppearPhase::Animating;
        }
        let t = ui.animate_with("appear", 1.0, motion).clamp(0.0, 1.0);
        entry.last_progress = t;
        if t >= 1.0 {
            self.entries.remove(&entity);
            return 1.0;
        }
        t
    }

    /// Returns the most recently sampled progress for `entity` if it is still pending/animating.
    pub fn current_progress(&self, entity: AppearEntity) -> Option<f32> {
        self.entries.get(&entity).map(|entry| entry.last_progress)
    }

    /// Returns the number of entities currently pending or playing an entrance animation.
    #[cfg(test)]
    pub fn active_count(&self) -> usize {
        self.entries.len()
    }
}

/// Wraps a keyed row in a structurally stable container that applies smooth fade-in, height
/// expansion (`overflow_hidden` + `max_h`), vertical padding/gap breathing, and gentle upward
/// glide while `progress < 1.0`, and becomes a plain zero-overhead container once settled.
///
/// The `build` closure receives [`AppearLayout`] and must return `(output, measured_row_height)`.
pub fn appear_reveal<R>(
    ui: &mut Ui<'_>,
    progress: f32,
    spec: AppearSpec,
    build: impl FnOnce(&mut Ui<'_>, AppearLayout) -> (R, f32),
) -> R {
    let cached_state = if progress < 1.0 {
        ui.local("appear_measured_h", || None::<(u8, Option<f32>)>)
    } else {
        None
    };
    let same_variant = cached_state.is_some_and(|(variant, _)| variant == spec.variant);
    let cached_full_h =
        cached_state.and_then(|(variant, h)| (variant == spec.variant).then_some(h)?);

    let layout = AppearLayout::compute(progress, cached_full_h, spec);

    let mut wrapper = ui.column().w_fill();
    if layout.animating {
        if let Some(max_h) = layout.reveal_max_h {
            wrapper = wrapper.max_h(max_h).overflow_hidden();
        }
        wrapper = wrapper.opacity(layout.opacity);
    }

    let (output, measured_row_h) = wrapper.children(|ui| build(ui, layout));

    if layout.animating {
        let next_full_h = if same_variant && measured_row_h.is_finite() && measured_row_h > 0.0 {
            Some(layout.settled_height_from(measured_row_h, spec))
        } else {
            cached_full_h
        };
        ui.local_mut(
            "appear_measured_h",
            || None::<(u8, Option<f32>)>,
            |slot| *slot = Some((spec.variant, next_full_h)),
        );
    }

    output
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cpui::Easing;
    use uuid::Uuid;

    use super::{
        APPEAR_DURATION_SECS, AppearEntity, AppearLayout, AppearSpec, AppearTracker, appear_motion,
    };

    #[test]
    fn motion_uses_220ms_standard_deceleration_bezier() {
        let motion = appear_motion();
        assert_eq!(motion.seconds, APPEAR_DURATION_SECS);
        assert_eq!(motion.easing, Easing::CubicBezier(0.2, 0.0, 0.0, 1.0));
        assert_eq!(motion.easing.at(0.0), 0.0);
        assert!(motion.easing.at(0.35) > 0.5);
        assert_eq!(motion.easing.at(1.0), 1.0);
    }

    #[test]
    fn appear_layout_handles_boundary_and_non_finite_values_safely() {
        for spec in [
            AppearSpec::TASK_SELECTED,
            AppearSpec::TASK_UNSELECTED,
            AppearSpec::OUTLINE_ROW,
        ] {
            let start = AppearLayout::compute(0.0, None, spec);
            assert!(start.animating);
            assert_eq!(start.opacity, 0.0);
            assert!(start.reveal_max_h.is_some_and(|h| h >= 1.0));
            assert!(start.offset_y >= 0.0);
            assert!(start.py >= 0.0);
            assert!(start.gap >= 0.0);

            let mid = AppearLayout::compute(0.5, Some(spec.estimated_h), spec);
            assert!(mid.animating);
            assert!(mid.opacity > start.opacity && mid.opacity < 1.0);
            assert!(mid.reveal_max_h.unwrap() > start.reveal_max_h.unwrap());
            assert!(mid.offset_y < start.offset_y);
            assert!(mid.py > start.py && mid.py < spec.py_full);

            let settled = AppearLayout::compute(1.0, Some(spec.estimated_h), spec);
            assert!(!settled.animating);
            assert_eq!(settled.opacity, 1.0);
            assert_eq!(settled.reveal_max_h, None);
            assert_eq!(settled.offset_y, 0.0);
            assert_eq!(settled.py, spec.py_full);
            assert_eq!(settled.gap, spec.gap_full);

            // Non-finite or out-of-range inputs never panic or emit negative dimensions.
            let nan_layout = AppearLayout::compute(f32::NAN, Some(-10.0), spec);
            assert!(!nan_layout.animating);
            assert_eq!(nan_layout.opacity, 1.0);

            let neg_layout = AppearLayout::compute(-0.5, Some(0.0), spec);
            assert!(neg_layout.animating);
            assert_eq!(neg_layout.opacity, 0.0);
            assert!(neg_layout.reveal_max_h.is_some_and(|h| h >= 1.0));
        }
    }

    #[test]
    fn settled_height_reconstructs_exact_resting_card_height() {
        let spec = AppearSpec::TASK_SELECTED;
        let content_h = 54.0_f32;
        let expected_settled_h =
            content_h + 2.0 * spec.py_full + f32::from(spec.gap_count) * spec.gap_full;
        for t in [0.0_f32, 0.25, 0.6, 0.95] {
            let layout = AppearLayout::compute(t, None, spec);
            let current_row_h =
                content_h + 2.0 * layout.py + f32::from(spec.gap_count) * layout.gap;
            let reconstructed = layout.settled_height_from(current_row_h, spec);
            assert!(
                (reconstructed - expected_settled_h).abs() < 1e-4,
                "t={t}: expected {expected_settled_h}, got {reconstructed}"
            );
        }
    }

    #[test]
    fn pending_entries_expire_by_frame_clock_even_across_idle_gap() {
        let mut tracker = AppearTracker::default();
        let tag = AppearEntity::Tag(Uuid::new_v4());

        tracker.begin_pass(Duration::from_secs(10));
        tracker.mark_new(tag);
        tracker.end_pass();
        assert_eq!(tracker.active_count(), 1);

        // Within TTL (100 ms later) -> still pending.
        tracker.begin_pass(Duration::from_millis(10_100));
        assert_eq!(tracker.active_count(), 1);
        tracker.end_pass();
        assert_eq!(tracker.active_count(), 1);

        // After 60 s idle with zero intermediate passes -> pruned immediately in begin_pass.
        tracker.begin_pass(Duration::from_secs(70));
        assert_eq!(tracker.active_count(), 0);
        assert_eq!(tracker.current_progress(tag), None);
    }
}
