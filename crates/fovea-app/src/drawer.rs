//! Smooth CPUI-native clipping-slot slide transitions for collapsible side drawers
//! (right-hand inspector and left-hand navigation/outline sidebar).
//!
//! # Anti-reflow clipping principle
//! During an open or close transition (`0.0 < progress < 1.0`), the outer clipping slot
//! animates its width as `(full_width * progress).round()` with `overflow_hidden()`, while
//! the inner content container stays pinned to its exact resting `full_width`. As a result,
//! cards, switches, and wrapped text inside the drawer slide cleanly from/to the window edge
//! without ever narrowing or reflowing mid-flight.
//!
//! # Zero-CPU steady state
//! [`sample_progress`] delegates directly to [`cpui::Ui::animate_with`], which:
//! - initializes at `target` on frame 0 (no unwanted entrance slide on app startup),
//! - smoothly reverses from the live intermediate value whenever `target` flips mid-flight,
//! - honors reduced motion (`theme.motion == 0.0`) by settling immediately, and
//! - stops requesting repaints the instant `progress == target`.

use cpui::{Motion, Ui};

/// Duration (in seconds) for expanding a side drawer (`200 ms`).
pub const DRAWER_OPEN_DURATION_SECS: f32 = 0.20;

/// Duration (in seconds) for collapsing a side drawer (`185 ms`).
pub const DRAWER_CLOSE_DURATION_SECS: f32 = 0.185;

/// Progress threshold at or below which a closing drawer unmounts its inner subtree completely.
pub const DRAWER_CLOSE_EPSILON: f32 = 0.002;

/// Minimum opacity applied at `progress == 0.0` so the sliding surface fades smoothly without
/// popping abruptly.
pub const DRAWER_MIN_OPACITY: f32 = 0.25;

/// Smooth standard deceleration curve (`cubic-bezier(0.2, 0.0, 0.0, 1.0)`) for expanding a drawer.
pub fn drawer_open_motion() -> Motion {
    Motion::new(DRAWER_OPEN_DURATION_SECS).cubic_bezier(0.2, 0.0, 0.0, 1.0)
}

/// Slightly brisker deceleration curve (`cubic-bezier(0.2, 0.0, 0.0, 1.0)`) for collapsing a drawer.
pub fn drawer_close_motion() -> Motion {
    Motion::new(DRAWER_CLOSE_DURATION_SECS).cubic_bezier(0.2, 0.0, 0.0, 1.0)
}

/// Which horizontal window edge a collapsible drawer slides from and retracts into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawerSide {
    /// Left-edge drawer (icon rail + optional secondary outline).
    ///
    /// Anchors the inner fixed-width content to the slot's right edge via negative horizontal
    /// offset `-(full_width - slot_width)` so the drawer glides rigidly out from / back into the
    /// left window edge alongside the stage boundary.
    Left,
    /// Right-edge drawer (inspector panel).
    ///
    /// Anchors the inner fixed-width content to the slot's left edge (`offset_x == 0.0`) so as
    /// the slot grows/shrinks against the right window edge, the drawer glides rigidly out from /
    /// back into the right window edge.
    Right,
}

/// Per-frame layout metrics for a collapsible side drawer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DrawerLayout {
    /// Clamped transition progress in `[0.0, 1.0]`.
    pub progress: f32,
    /// Whether the drawer subtree should be mounted on this frame.
    pub mounted: bool,
    /// Whether the drawer is currently mid-transition (`0 < progress < 1` or closing above epsilon).
    pub animating: bool,
    /// True while sliding closed (`!target_open && mounted`). Inner controls must be disabled and
    /// non-interactive during this phase.
    pub closing: bool,
    /// Resting full width (logical px) that the inner content container stays pinned to.
    pub full_width: f32,
    /// Animated outer clipping-slot width (logical px), rounded to whole logical pixels.
    pub slot_width: f32,
    /// Horizontal translation offset (logical px) applied to the inner fixed-width container.
    pub content_offset_x: f32,
    /// Subtle content opacity (`DRAWER_MIN_OPACITY + (1 - DRAWER_MIN_OPACITY) * progress`).
    pub opacity: f32,
}

impl DrawerLayout {
    /// Computes clamped, panic-free clipping-slot geometry for a drawer on `side`.
    pub fn compute(progress: f32, target_open: bool, full_width: f32, side: DrawerSide) -> Self {
        let p = if progress.is_finite() {
            progress.clamp(0.0, 1.0)
        } else if target_open {
            1.0
        } else {
            0.0
        };
        let full_w = if full_width.is_finite() {
            full_width.max(0.0)
        } else {
            0.0
        };

        if full_w <= 0.0 || (!target_open && p <= DRAWER_CLOSE_EPSILON) {
            return Self {
                progress: if target_open { p } else { 0.0 },
                mounted: false,
                animating: false,
                closing: false,
                full_width: full_w,
                slot_width: 0.0,
                content_offset_x: 0.0,
                opacity: 0.0,
            };
        }

        if target_open && p >= 1.0 - f32::EPSILON {
            return Self {
                progress: 1.0,
                mounted: true,
                animating: false,
                closing: false,
                full_width: full_w,
                slot_width: full_w,
                content_offset_x: 0.0,
                opacity: 1.0,
            };
        }

        let slot_w = (full_w * p).round().clamp(0.0, full_w);
        let content_offset_x = match side {
            DrawerSide::Left => -(full_w - slot_w),
            DrawerSide::Right => 0.0,
        };
        let opacity =
            (DRAWER_MIN_OPACITY + (1.0 - DRAWER_MIN_OPACITY) * p).clamp(DRAWER_MIN_OPACITY, 1.0);

        Self {
            progress: p,
            mounted: true,
            animating: true,
            closing: !target_open,
            full_width: full_w,
            slot_width: slot_w,
            content_offset_x,
            opacity,
        }
    }
}

/// Samples and advances the drawer's CPUI transition progress in `[0.0, 1.0]`.
///
/// Must be called unconditionally every frame at a stable position in the UI tree so CPUI keeps
/// the transition entry alive while closed and never triggers a spurious startup animation.
pub fn sample_progress(ui: &mut Ui<'_>, key: &'static str, target_open: bool) -> f32 {
    let (target, motion) = if target_open {
        (1.0, drawer_open_motion())
    } else {
        (0.0, drawer_close_motion())
    };
    ui.animate_with(key, target, motion).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use cpui::Easing;

    use super::{
        DRAWER_CLOSE_DURATION_SECS, DRAWER_CLOSE_EPSILON, DRAWER_MIN_OPACITY,
        DRAWER_OPEN_DURATION_SECS, DrawerLayout, DrawerSide, drawer_close_motion,
        drawer_open_motion,
    };

    #[test]
    fn drawer_motions_use_smooth_deceleration_within_target_durations() {
        let open = drawer_open_motion();
        let close = drawer_close_motion();

        assert_eq!(open.seconds, DRAWER_OPEN_DURATION_SECS);
        assert_eq!(close.seconds, DRAWER_CLOSE_DURATION_SECS);
        assert!((0.18..=0.22).contains(&open.seconds));
        assert!((0.18..=0.20).contains(&close.seconds));
        assert_eq!(open.easing, Easing::CubicBezier(0.2, 0.0, 0.0, 1.0));
        assert_eq!(close.easing, Easing::CubicBezier(0.2, 0.0, 0.0, 1.0));
        assert_eq!(open.easing.at(0.0), 0.0);
        assert!(open.easing.at(0.35) > 0.5);
        assert_eq!(open.easing.at(1.0), 1.0);
    }

    #[test]
    fn drawer_layout_computes_non_reflowing_slot_and_offsets_for_left_and_right_sides() {
        let full_w = 300.0;

        // Settled closed -> unmounted, zero slot width.
        let closed = DrawerLayout::compute(0.0, false, full_w, DrawerSide::Right);
        assert!(!closed.mounted);
        assert!(!closed.animating);
        assert!(!closed.closing);
        assert_eq!(closed.slot_width, 0.0);

        // At or below epsilon while closing -> unmounted cleanly.
        let near_zero =
            DrawerLayout::compute(DRAWER_CLOSE_EPSILON, false, full_w, DrawerSide::Right);
        assert!(!near_zero.mounted);
        assert_eq!(near_zero.slot_width, 0.0);

        // Above epsilon while closing -> still mounted and marked closing for smooth slide-out.
        let closing_mid = DrawerLayout::compute(0.5, false, full_w, DrawerSide::Right);
        assert!(closing_mid.mounted);
        assert!(closing_mid.animating);
        assert!(closing_mid.closing);
        assert_eq!(closing_mid.full_width, full_w);
        assert_eq!(closing_mid.slot_width, 150.0);
        assert_eq!(closing_mid.content_offset_x, 0.0);
        assert!((closing_mid.opacity - (DRAWER_MIN_OPACITY + 0.75 * 0.5)).abs() < 1e-5);

        // Left drawer anchors content to the right edge of the slot via negative offset so the
        // sidebar glides rigidly out from / back into the left window edge.
        let left_mid = DrawerLayout::compute(0.4, true, 250.0, DrawerSide::Left);
        assert!(left_mid.mounted);
        assert!(left_mid.animating);
        assert!(!left_mid.closing);
        assert_eq!(left_mid.full_width, 250.0);
        assert_eq!(left_mid.slot_width, 100.0);
        assert_eq!(left_mid.content_offset_x, -150.0);

        // Settled open -> full width, opacity 1.0, animating == false.
        let open = DrawerLayout::compute(1.0, true, full_w, DrawerSide::Left);
        assert!(open.mounted);
        assert!(!open.animating);
        assert!(!open.closing);
        assert_eq!(open.slot_width, full_w);
        assert_eq!(open.content_offset_x, 0.0);
        assert_eq!(open.opacity, 1.0);
    }

    #[test]
    fn drawer_layout_handles_non_finite_and_zero_width_safely() {
        let nan_open = DrawerLayout::compute(f32::NAN, true, 300.0, DrawerSide::Right);
        assert!(nan_open.mounted);
        assert!(!nan_open.animating);
        assert_eq!(nan_open.slot_width, 300.0);

        let nan_closed = DrawerLayout::compute(f32::NAN, false, 300.0, DrawerSide::Right);
        assert!(!nan_closed.mounted);
        assert_eq!(nan_closed.slot_width, 0.0);

        let zero_w = DrawerLayout::compute(0.5, true, 0.0, DrawerSide::Left);
        assert!(!zero_w.mounted);
        assert_eq!(zero_w.slot_width, 0.0);

        let neg_w = DrawerLayout::compute(0.5, true, -20.0, DrawerSide::Right);
        assert!(!neg_w.mounted);
        assert_eq!(neg_w.slot_width, 0.0);
    }
}
