use gpui::{Axis, Point, point};
use std::time::{Duration, Instant};

const MOUSE_WHEEL_ANIMATION_DURATION: Duration = Duration::from_millis(100);
const KEYBOARD_ANIMATION_DURATION: Duration = Duration::from_millis(150);
const SETTLE_EPSILON: f64 = 0.005;
const MIN_ANIMATION_DURATION_SECONDS: f64 = 1e-4;
const MIN_CLAMP_VIEWPORT_EXTENT: f64 = 20.0;
const MAX_ANIMATED_VIEWPORT_MULTIPLIER: f64 = 1.5;

// A cubic Hermite curve p(u) = (1 - u)^2 * (p0 + (2*p0 + m0)*u) with p(1) = p'(1) = 0
// stays strictly monotonic and never overshoots 0 iff -m0 / p0 <= 3.0.
// At -m0 / p0 == 3.0 it reduces to cubic ease-out p0 * (1 - u)^3 with instant start.
const MAX_SAME_DIRECTION_SLOPE: f64 = 3.0;

// Bounds reverse-direction velocity so high-speed reversals decelerate smoothly
// without drifting excessively in the previous direction (at most ~10.2% of start_offset).
const MAX_REVERSE_SLOPE: f64 = 1.5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollAnimationKind {
    MouseWheel,
    Keyboard,
}

impl ScrollAnimationKind {
    pub(crate) const fn base_duration(self) -> Duration {
        match self {
            Self::MouseWheel => MOUSE_WHEEL_ANIMATION_DURATION,
            Self::Keyboard => KEYBOARD_ANIMATION_DURATION,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScrollBehavior {
    #[default]
    Instant,
    RequestAnimation(ScrollAnimationKind),
}

impl ScrollBehavior {
    pub const fn instant() -> Self {
        Self::Instant
    }

    pub const fn animated(kind: ScrollAnimationKind) -> Self {
        Self::RequestAnimation(kind)
    }

    pub const fn mouse_wheel() -> Self {
        Self::RequestAnimation(ScrollAnimationKind::MouseWheel)
    }

    pub const fn keyboard() -> Self {
        Self::RequestAnimation(ScrollAnimationKind::Keyboard)
    }

    pub const fn is_animated(self) -> bool {
        matches!(self, Self::RequestAnimation(_))
    }

    pub const fn animation_kind(self) -> Option<ScrollAnimationKind> {
        match self {
            Self::Instant => None,
            Self::RequestAnimation(kind) => Some(kind),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ScrollViewportExtent {
    pub columns: Option<f64>,
    pub lines: Option<f64>,
}

impl ScrollViewportExtent {
    pub(crate) const fn new(columns: Option<f64>, lines: Option<f64>) -> Self {
        Self { columns, lines }
    }

    pub(crate) fn max_animated_distance(self) -> Point<f64> {
        point(
            max_animated_distance_for_extent(self.columns),
            max_animated_distance_for_extent(self.lines),
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ScrollAnimationSample {
    pub offset: Point<f64>,
    pub is_active: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct AxisEvaluation {
    offset: f64,
    velocity: f64,
    is_active: bool,
}

impl AxisEvaluation {
    const SETTLED: Self = Self {
        offset: 0.0,
        velocity: 0.0,
        is_active: false,
    };
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct AxisAnimation {
    start_time: Instant,
    duration_seconds: f64,
    start_offset: f64,
    initial_slope: f64,
}

impl AxisAnimation {
    fn evaluate(&self, now: Instant) -> AxisEvaluation {
        if !self.duration_seconds.is_finite()
            || self.duration_seconds < MIN_ANIMATION_DURATION_SECONDS
            || !self.start_offset.is_finite()
            || !self.initial_slope.is_finite()
        {
            return AxisEvaluation::SETTLED;
        }

        let elapsed_seconds = now
            .checked_duration_since(self.start_time)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64());

        if !elapsed_seconds.is_finite() || elapsed_seconds >= self.duration_seconds {
            return AxisEvaluation::SETTLED;
        }

        if elapsed_seconds == 0.0 {
            if self.start_offset.abs() < SETTLE_EPSILON {
                return AxisEvaluation::SETTLED;
            }
            return AxisEvaluation {
                offset: self.start_offset,
                velocity: self.initial_slope / self.duration_seconds,
                is_active: true,
            };
        }

        let progress = (elapsed_seconds / self.duration_seconds).clamp(0.0, 1.0);
        let remaining = 1.0 - progress;
        let cubic_coefficient = 2.0 * self.start_offset + self.initial_slope;
        let offset = remaining * remaining * (self.start_offset + cubic_coefficient * progress);
        let slope = remaining * (self.initial_slope - 3.0 * cubic_coefficient * progress);
        let velocity = slope / self.duration_seconds;

        if !offset.is_finite() || !velocity.is_finite() || offset.abs() < SETTLE_EPSILON {
            return AxisEvaluation::SETTLED;
        }

        AxisEvaluation {
            offset,
            velocity,
            is_active: true,
        }
    }
}

/// Tracks remaining visual scroll deltas relative to the editor's logical `ScrollAnchor`.
///
/// The visual scroll position is `logical_target + visual_offset`, decaying `visual_offset`
/// smoothly to `(0.0, 0.0)`. Callers must pass `now` from GPUI's executor clock rather than
/// reading wall-clock time directly so animations remain deterministic in tests.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ScrollAnimation {
    horizontal: Option<AxisAnimation>,
    vertical: Option<AxisAnimation>,
}

impl Default for ScrollAnimation {
    fn default() -> Self {
        Self::new()
    }
}

impl ScrollAnimation {
    pub(crate) const fn new() -> Self {
        Self {
            horizontal: None,
            vertical: None,
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.horizontal.is_some() || self.vertical.is_some()
    }

    pub(crate) fn is_active_at(&self, now: Instant) -> bool {
        self.horizontal
            .is_some_and(|animation| animation.evaluate(now).is_active)
            || self
                .vertical
                .is_some_and(|animation| animation.evaluate(now).is_active)
    }

    pub(crate) fn current_offset(&self, now: Instant) -> Point<f64> {
        let horizontal = self
            .horizontal
            .map_or(0.0, |animation| animation.evaluate(now).offset);
        let vertical = self
            .vertical
            .map_or(0.0, |animation| animation.evaluate(now).offset);
        point(horizontal, vertical)
    }

    #[cfg(test)]
    fn current_velocity(&self, now: Instant) -> Point<f64> {
        let horizontal = self
            .horizontal
            .map_or(0.0, |animation| animation.evaluate(now).velocity);
        let vertical = self
            .vertical
            .map_or(0.0, |animation| animation.evaluate(now).velocity);
        point(horizontal, vertical)
    }

    pub(crate) fn sample(&mut self, now: Instant) -> ScrollAnimationSample {
        let horizontal = sample_axis(&mut self.horizontal, now);
        let vertical = sample_axis(&mut self.vertical, now);
        ScrollAnimationSample {
            offset: point(horizontal.offset, vertical.offset),
            is_active: horizontal.is_active || vertical.is_active,
        }
    }

    pub(crate) fn animate_delta(
        &mut self,
        target_delta: Point<f64>,
        kind: ScrollAnimationKind,
        viewport: ScrollViewportExtent,
        now: Instant,
    ) {
        let max_distance = viewport.max_animated_distance();
        let base_duration_seconds = kind.base_duration().as_secs_f64();

        animate_axis(
            &mut self.horizontal,
            target_delta.x,
            max_distance.x,
            base_duration_seconds,
            now,
        );
        animate_axis(
            &mut self.vertical,
            target_delta.y,
            max_distance.y,
            base_duration_seconds,
            now,
        );
    }

    pub(crate) fn cancel(&mut self) {
        self.horizontal = None;
        self.vertical = None;
    }

    pub(crate) fn cancel_axis(&mut self, axis: Axis) {
        match axis {
            Axis::Horizontal => self.horizontal = None,
            Axis::Vertical => self.vertical = None,
        }
    }

    pub(crate) fn take_offset_and_cancel(&mut self, now: Instant) -> Point<f64> {
        let offset = self.current_offset(now);
        self.cancel();
        offset
    }
}

fn max_animated_distance_for_extent(visible_extent: Option<f64>) -> f64 {
    let clamped_extent = visible_extent
        .filter(|extent| extent.is_finite() && *extent > 0.0)
        .unwrap_or(MIN_CLAMP_VIEWPORT_EXTENT)
        .max(MIN_CLAMP_VIEWPORT_EXTENT);
    clamped_extent * MAX_ANIMATED_VIEWPORT_MULTIPLIER
}

fn sample_axis(axis: &mut Option<AxisAnimation>, now: Instant) -> AxisEvaluation {
    let Some(animation) = *axis else {
        return AxisEvaluation::SETTLED;
    };
    let evaluation = animation.evaluate(now);
    if !evaluation.is_active {
        *axis = None;
    }
    evaluation
}

fn animate_axis(
    axis: &mut Option<AxisAnimation>,
    target_delta: f64,
    max_distance: f64,
    base_duration_seconds: f64,
    now: Instant,
) {
    if !target_delta.is_finite() || target_delta == 0.0 {
        return;
    }

    let previous = sample_axis(axis, now);
    let raw_start_offset = previous.offset - target_delta;
    if !raw_start_offset.is_finite() || raw_start_offset.abs() < SETTLE_EPSILON {
        *axis = None;
        return;
    }

    let start_offset = raw_start_offset.clamp(-max_distance, max_distance);
    let is_huge_jump = target_delta.abs() > max_distance;

    if !previous.is_active || is_huge_jump {
        *axis = Some(AxisAnimation {
            start_time: now,
            duration_seconds: base_duration_seconds,
            start_offset,
            initial_slope: -MAX_SAME_DIRECTION_SLOPE * start_offset,
        });
        return;
    }

    let velocity = previous.velocity;
    let direction_product = velocity * start_offset;

    if direction_product < 0.0 {
        // Current velocity already moves visual_offset toward 0.0 (same scroll direction).
        // Shorten duration when speed would otherwise exceed the monotonic slope ceiling.
        let max_velocity_for_base_duration =
            MAX_SAME_DIRECTION_SLOPE * start_offset.abs() / base_duration_seconds;
        if velocity.abs() > max_velocity_for_base_duration {
            let adjusted_duration = MAX_SAME_DIRECTION_SLOPE * start_offset.abs() / velocity.abs();
            if !adjusted_duration.is_finite() || adjusted_duration < MIN_ANIMATION_DURATION_SECONDS
            {
                *axis = None;
                return;
            }
            *axis = Some(AxisAnimation {
                start_time: now,
                duration_seconds: adjusted_duration,
                start_offset,
                initial_slope: -MAX_SAME_DIRECTION_SLOPE * start_offset,
            });
        } else {
            *axis = Some(AxisAnimation {
                start_time: now,
                duration_seconds: base_duration_seconds,
                start_offset,
                initial_slope: velocity * base_duration_seconds,
            });
        }
    } else if direction_product > 0.0 {
        // Direction reversed mid-animation: preserve reversal continuity with bounded drift.
        let max_reverse_slope = MAX_REVERSE_SLOPE * start_offset.abs();
        let initial_slope =
            (velocity * base_duration_seconds).clamp(-max_reverse_slope, max_reverse_slope);
        *axis = Some(AxisAnimation {
            start_time: now,
            duration_seconds: base_duration_seconds,
            start_offset,
            initial_slope,
        });
    } else {
        *axis = Some(AxisAnimation {
            start_time: now,
            duration_seconds: base_duration_seconds,
            start_offset,
            initial_slope: -MAX_SAME_DIRECTION_SLOPE * start_offset,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn standard_viewport() -> ScrollViewportExtent {
        ScrollViewportExtent::new(Some(80.0), Some(40.0))
    }

    #[test]
    fn scroll_behavior_constructors() {
        assert_eq!(ScrollBehavior::default(), ScrollBehavior::Instant);
        assert!(!ScrollBehavior::instant().is_animated());
        assert_eq!(ScrollBehavior::instant().animation_kind(), None);

        let wheel = ScrollBehavior::mouse_wheel();
        assert_eq!(
            wheel,
            ScrollBehavior::animated(ScrollAnimationKind::MouseWheel)
        );
        assert!(wheel.is_animated());
        assert_eq!(
            wheel.animation_kind(),
            Some(ScrollAnimationKind::MouseWheel)
        );

        let keyboard = ScrollBehavior::keyboard();
        assert_eq!(
            keyboard,
            ScrollBehavior::animated(ScrollAnimationKind::Keyboard)
        );
        assert!(keyboard.is_animated());
        assert_eq!(
            keyboard.animation_kind(),
            Some(ScrollAnimationKind::Keyboard)
        );
    }

    #[test]
    fn mouse_wheel_monotonicity_instant_start_and_arrival() {
        let start_time = Instant::now();
        let mut animation = ScrollAnimation::new();
        let target_delta = 3.0;

        animation.animate_delta(
            point(0.0, target_delta),
            ScrollAnimationKind::MouseWheel,
            standard_viewport(),
            start_time,
        );

        assert!(animation.is_active());
        let initial_sample = animation.sample(start_time);
        assert!(initial_sample.is_active);
        assert!((initial_sample.offset.y - (-target_delta)).abs() < 1e-9);
        assert_eq!(initial_sample.offset.x, 0.0);

        let mut previous_offset = initial_sample.offset.y;
        for elapsed_ms in (8..=96).step_by(8) {
            let sample = animation.sample(start_time + Duration::from_millis(elapsed_ms));
            assert!(
                sample.offset.y >= previous_offset,
                "offset moved backwards at {elapsed_ms}ms: {previous_offset} -> {}",
                sample.offset.y
            );
            assert!(
                sample.offset.y <= 0.0,
                "offset overshot target at {elapsed_ms}ms: {}",
                sample.offset.y
            );
            previous_offset = sample.offset.y;
        }

        // Cubic ease-out covers 87.5% of the distance by halfway (50ms of 100ms).
        let mut halfway_check = ScrollAnimation::new();
        halfway_check.animate_delta(
            point(0.0, target_delta),
            ScrollAnimationKind::MouseWheel,
            standard_viewport(),
            start_time,
        );
        let halfway_offset = halfway_check
            .sample(start_time + Duration::from_millis(50))
            .offset
            .y;
        let expected_halfway = -target_delta * 0.125;
        assert!((halfway_offset - expected_halfway).abs() < 1e-9);

        let end_sample = animation.sample(start_time + MOUSE_WHEEL_ANIMATION_DURATION);
        assert!(!end_sample.is_active);
        assert_eq!(end_sample.offset, point(0.0, 0.0));
        assert!(!animation.is_active());
    }

    #[test]
    fn keyboard_monotonicity_and_distinct_duration() {
        let start_time = Instant::now();
        let mut animation = ScrollAnimation::new();
        let target_delta = -20.0;

        animation.animate_delta(
            point(0.0, target_delta),
            ScrollAnimationKind::Keyboard,
            standard_viewport(),
            start_time,
        );

        let initial_sample = animation.sample(start_time);
        assert!(initial_sample.is_active);
        assert!((initial_sample.offset.y - 20.0).abs() < 1e-9);

        // Still active at 100ms because keyboard duration is 150ms.
        let at_wheel_end = animation.sample(start_time + MOUSE_WHEEL_ANIMATION_DURATION);
        assert!(at_wheel_end.is_active);
        assert!(at_wheel_end.offset.y > 0.0);

        let mut previous_offset = at_wheel_end.offset.y;
        for elapsed_ms in (108..=148).step_by(8) {
            let sample = animation.sample(start_time + Duration::from_millis(elapsed_ms));
            assert!(sample.offset.y <= previous_offset);
            assert!(sample.offset.y >= 0.0);
            previous_offset = sample.offset.y;
        }

        let end_sample = animation.sample(start_time + KEYBOARD_ANIMATION_DURATION);
        assert!(!end_sample.is_active);
        assert_eq!(end_sample.offset, point(0.0, 0.0));
    }

    #[test]
    fn same_direction_retargeting_preserves_velocity_and_never_overshoots() {
        let start_time = Instant::now();
        let mut animation = ScrollAnimation::new();
        let mut logical_target_y = 0.0;

        logical_target_y += 3.0;
        animation.animate_delta(
            point(0.0, 3.0),
            ScrollAnimationKind::MouseWheel,
            standard_viewport(),
            start_time,
        );

        let retarget_time = start_time + Duration::from_millis(35);
        let offset_before = animation.current_offset(retarget_time).y;
        let visual_before = logical_target_y + offset_before;
        let velocity_before = animation.current_velocity(retarget_time).y;
        assert!(velocity_before > 0.0);

        logical_target_y += 3.0;
        animation.animate_delta(
            point(0.0, 3.0),
            ScrollAnimationKind::MouseWheel,
            standard_viewport(),
            retarget_time,
        );

        let offset_after = animation.current_offset(retarget_time).y;
        let visual_after = logical_target_y + offset_after;
        let velocity_after = animation.current_velocity(retarget_time).y;

        assert!(
            (visual_after - visual_before).abs() < 1e-9,
            "visual position jumped on retarget: {visual_before} -> {visual_after}"
        );
        assert!(
            (velocity_after - velocity_before).abs() < 1e-9,
            "velocity dropped on retarget: {velocity_before} -> {velocity_after}"
        );

        let mut previous_visual = visual_after;
        for step_ms in (8..=104).step_by(8) {
            let sample = animation.sample(retarget_time + Duration::from_millis(step_ms));
            let visual_position = logical_target_y + sample.offset.y;
            assert!(
                visual_position >= previous_visual - 1e-9,
                "backward jerk at +{step_ms}ms: {previous_visual} -> {visual_position}"
            );
            assert!(
                visual_position <= logical_target_y + 1e-9,
                "overshot target at +{step_ms}ms: {visual_position} > {logical_target_y}"
            );
            previous_visual = visual_position;
        }

        let settled = animation.sample(retarget_time + MOUSE_WHEEL_ANIMATION_DURATION);
        assert!(!settled.is_active);
        assert_eq!(settled.offset.y, 0.0);
    }

    #[test]
    fn same_direction_high_velocity_retarget_shortens_duration_without_overshoot() {
        let start_time = Instant::now();
        let mut animation = ScrollAnimation::new();
        let mut logical_target_y = 30.0;

        animation.animate_delta(
            point(0.0, 30.0),
            ScrollAnimationKind::MouseWheel,
            standard_viewport(),
            start_time,
        );

        // At 20ms, visual_position is moving very fast (~576 rows/s) with ~15.36 rows left.
        // Pulling logical target back by 13 rows leaves ~2.36 rows in the same direction,
        // so base_duration would overshoot unless duration is shortened.
        let retarget_time = start_time + Duration::from_millis(20);
        let visual_before = logical_target_y + animation.current_offset(retarget_time).y;
        let velocity_before = animation.current_velocity(retarget_time).y;

        logical_target_y -= 13.0;
        animation.animate_delta(
            point(0.0, -13.0),
            ScrollAnimationKind::MouseWheel,
            standard_viewport(),
            retarget_time,
        );

        let visual_after = logical_target_y + animation.current_offset(retarget_time).y;
        let velocity_after = animation.current_velocity(retarget_time).y;
        assert!((visual_after - visual_before).abs() < 1e-9);
        assert!((velocity_after - velocity_before).abs() < 1e-9);

        let mut previous_offset = animation.current_offset(retarget_time).y;
        assert!(previous_offset < 0.0);
        for step_ms in 1..=30 {
            let sample = animation.sample(retarget_time + Duration::from_millis(step_ms));
            assert!(
                sample.offset.y >= previous_offset - 1e-9,
                "moved backwards at +{step_ms}ms"
            );
            assert!(
                sample.offset.y <= 0.0,
                "overshot target at +{step_ms}ms: {}",
                sample.offset.y
            );
            previous_offset = sample.offset.y;
        }
        assert!(!animation.is_active());
    }

    #[test]
    fn smooth_direction_reversal_vertical_and_horizontal() {
        let start_time = Instant::now();
        let mut animation = ScrollAnimation::new();
        let mut logical_target = point(0.0, 0.0);

        logical_target += point(20.0, 10.0);
        animation.animate_delta(
            point(20.0, 10.0),
            ScrollAnimationKind::Keyboard,
            standard_viewport(),
            start_time,
        );

        let reverse_time = start_time + Duration::from_millis(50);
        let visual_before = logical_target + animation.current_offset(reverse_time);

        logical_target += point(-30.0, -15.0);
        animation.animate_delta(
            point(-30.0, -15.0),
            ScrollAnimationKind::Keyboard,
            standard_viewport(),
            reverse_time,
        );

        let initial_reversal_offset = animation.current_offset(reverse_time);
        let visual_after = logical_target + initial_reversal_offset;
        assert!((visual_after.x - visual_before.x).abs() < 1e-9);
        assert!((visual_after.y - visual_before.y).abs() < 1e-9);
        assert!(initial_reversal_offset.x > 0.0);
        assert!(initial_reversal_offset.y > 0.0);

        let max_allowed_x = initial_reversal_offset.x * 1.11;
        let max_allowed_y = initial_reversal_offset.y * 1.11;

        for step_ms in (5..=150).step_by(5) {
            let sample = animation.sample(reverse_time + Duration::from_millis(step_ms));
            assert!(
                sample.offset.x >= 0.0 && sample.offset.x <= max_allowed_x,
                "horizontal reversal out of bounds at +{step_ms}ms: {}",
                sample.offset.x
            );
            assert!(
                sample.offset.y >= 0.0 && sample.offset.y <= max_allowed_y,
                "vertical reversal out of bounds at +{step_ms}ms: {}",
                sample.offset.y
            );
        }

        let settled = animation.sample(reverse_time + KEYBOARD_ANIMATION_DURATION);
        assert!(!settled.is_active);
        assert_eq!(settled.offset, point(0.0, 0.0));
    }

    #[test]
    fn reversal_landing_on_current_visual_position_settles_immediately() {
        let start_time = Instant::now();
        let mut animation = ScrollAnimation::new();

        animation.animate_delta(
            point(0.0, 10.0),
            ScrollAnimationKind::MouseWheel,
            standard_viewport(),
            start_time,
        );

        let reverse_time = start_time + Duration::from_millis(30);
        let current_offset = animation.current_offset(reverse_time).y;
        animation.animate_delta(
            point(0.0, current_offset),
            ScrollAnimationKind::MouseWheel,
            standard_viewport(),
            reverse_time,
        );

        assert!(!animation.is_active());
        assert_eq!(animation.current_offset(reverse_time), point(0.0, 0.0));
    }

    #[test]
    fn huge_jump_clamps_visual_offset_to_viewport_cap() {
        let start_time = Instant::now();
        let viewport = ScrollViewportExtent::new(Some(80.0), Some(40.0));
        let mut animation = ScrollAnimation::new();

        animation.animate_delta(
            point(500.0, 2000.0),
            ScrollAnimationKind::Keyboard,
            viewport,
            start_time,
        );

        let offset = animation.current_offset(start_time);
        assert!((offset.x - (-120.0)).abs() < 1e-9);
        assert!((offset.y - (-60.0)).abs() < 1e-9);

        // Negative huge jump clamps with positive offset.
        let mut reverse_jump = ScrollAnimation::new();
        reverse_jump.animate_delta(
            point(-500.0, -2000.0),
            ScrollAnimationKind::Keyboard,
            viewport,
            start_time,
        );
        let reverse_offset = reverse_jump.current_offset(start_time);
        assert!((reverse_offset.x - 120.0).abs() < 1e-9);
        assert!((reverse_offset.y - 60.0).abs() < 1e-9);

        // Unknown or tiny viewport falls back to minimum viewport floor (20 * 1.5 = 30).
        let mut fallback_jump = ScrollAnimation::new();
        fallback_jump.animate_delta(
            point(1000.0, 1000.0),
            ScrollAnimationKind::Keyboard,
            ScrollViewportExtent::new(None, Some(5.0)),
            start_time,
        );
        let fallback_offset = fallback_jump.current_offset(start_time);
        assert!((fallback_offset.x - (-30.0)).abs() < 1e-9);
        assert!((fallback_offset.y - (-30.0)).abs() < 1e-9);
    }

    #[test]
    fn cancel_and_take_offset_and_cancel_mid_animation() {
        let start_time = Instant::now();
        let mut animation = ScrollAnimation::new();

        animation.animate_delta(
            point(12.0, 8.0),
            ScrollAnimationKind::Keyboard,
            standard_viewport(),
            start_time,
        );

        let mid_time = start_time + Duration::from_millis(40);
        animation.cancel_axis(Axis::Horizontal);
        let after_horizontal_cancel = animation.current_offset(mid_time);
        assert_eq!(after_horizontal_cancel.x, 0.0);
        assert!(after_horizontal_cancel.y < 0.0);
        assert!(animation.is_active());

        let expected_vertical = after_horizontal_cancel.y;
        let handed_off = animation.take_offset_and_cancel(mid_time);
        assert_eq!(handed_off.x, 0.0);
        assert!((handed_off.y - expected_vertical).abs() < 1e-9);
        assert!(!animation.is_active());
        assert_eq!(animation.current_offset(mid_time), point(0.0, 0.0));

        animation.animate_delta(
            point(5.0, 5.0),
            ScrollAnimationKind::MouseWheel,
            standard_viewport(),
            mid_time,
        );
        assert!(animation.is_active());
        animation.cancel();
        assert!(!animation.is_active());
        assert_eq!(animation.current_offset(mid_time), point(0.0, 0.0));
    }

    #[test]
    fn back_to_back_animations_after_settling_reset_cleanly() {
        let start_time = Instant::now();
        let mut animation = ScrollAnimation::new();

        animation.animate_delta(
            point(0.0, 5.0),
            ScrollAnimationKind::MouseWheel,
            standard_viewport(),
            start_time,
        );

        let settled_time = start_time + Duration::from_millis(120);
        let settled_sample = animation.sample(settled_time);
        assert!(!settled_sample.is_active);
        assert_eq!(settled_sample.offset, point(0.0, 0.0));

        // Second animation after explicit sample().
        let second_start = start_time + Duration::from_millis(200);
        animation.animate_delta(
            point(0.0, 4.0),
            ScrollAnimationKind::MouseWheel,
            standard_viewport(),
            second_start,
        );
        let expected_fresh_velocity = 3.0 * 4.0 / MOUSE_WHEEL_ANIMATION_DURATION.as_secs_f64();
        assert!((animation.current_offset(second_start).y - (-4.0)).abs() < 1e-9);
        assert!(
            (animation.current_velocity(second_start).y - expected_fresh_velocity).abs() < 1e-9
        );

        // Third animation started long after second finished, without an intervening sample().
        let third_start = second_start + Duration::from_secs(5);
        animation.animate_delta(
            point(0.0, -6.0),
            ScrollAnimationKind::Keyboard,
            standard_viewport(),
            third_start,
        );
        assert!((animation.current_offset(third_start).y - 6.0).abs() < 1e-9);
        let third_halfway = animation
            .sample(third_start + Duration::from_millis(75))
            .offset
            .y;
        assert!((third_halfway - 6.0 * 0.125).abs() < 1e-9);
    }

    #[test]
    fn independent_horizontal_and_vertical_axes() {
        let start_time = Instant::now();
        let mut animation = ScrollAnimation::new();

        animation.animate_delta(
            point(0.0, 12.0),
            ScrollAnimationKind::Keyboard,
            standard_viewport(),
            start_time,
        );

        let horizontal_start = start_time + Duration::from_millis(60);
        let vertical_offset_before = animation.current_offset(horizontal_start).y;
        let vertical_velocity_before = animation.current_velocity(horizontal_start).y;

        animation.animate_delta(
            point(10.0, 0.0),
            ScrollAnimationKind::MouseWheel,
            standard_viewport(),
            horizontal_start,
        );

        assert!(
            (animation.current_offset(horizontal_start).y - vertical_offset_before).abs() < 1e-9
        );
        assert!(
            (animation.current_velocity(horizontal_start).y - vertical_velocity_before).abs()
                < 1e-9
        );
        assert!((animation.current_offset(horizontal_start).x - (-10.0)).abs() < 1e-9);

        // At t = 150ms, vertical settles while horizontal still has 10ms remaining.
        let at_vertical_end = start_time + KEYBOARD_ANIMATION_DURATION;
        let sample = animation.sample(at_vertical_end);
        assert!(sample.is_active);
        assert_eq!(sample.offset.y, 0.0);
        assert!(sample.offset.x < 0.0);

        // At t = 160ms, horizontal also settles.
        let at_horizontal_end = horizontal_start + MOUSE_WHEEL_ANIMATION_DURATION;
        let final_sample = animation.sample(at_horizontal_end);
        assert!(!final_sample.is_active);
        assert_eq!(final_sample.offset, point(0.0, 0.0));
    }

    #[test]
    fn edge_cases_non_finite_zero_delta_backwards_and_past_end_time() {
        let base_time = Instant::now() + Duration::from_secs(10);
        let mut animation = ScrollAnimation::new();

        // Zero and sub-epsilon deltas keep animation idle.
        animation.animate_delta(
            point(0.0, 0.0),
            ScrollAnimationKind::MouseWheel,
            standard_viewport(),
            base_time,
        );
        assert!(!animation.is_active());

        animation.animate_delta(
            point(0.001, -0.002),
            ScrollAnimationKind::MouseWheel,
            standard_viewport(),
            base_time,
        );
        assert!(!animation.is_active());

        // Non-finite deltas are safely ignored and do not poison state.
        animation.animate_delta(
            point(f64::NAN, f64::INFINITY),
            ScrollAnimationKind::MouseWheel,
            standard_viewport(),
            base_time,
        );
        assert!(!animation.is_active());
        assert_eq!(animation.current_offset(base_time), point(0.0, 0.0));

        // Non-finite / negative viewport extents fall back cleanly.
        animation.animate_delta(
            point(f64::NEG_INFINITY, 100.0),
            ScrollAnimationKind::Keyboard,
            ScrollViewportExtent::new(Some(f64::NAN), Some(-50.0)),
            base_time,
        );
        assert!(animation.is_active());
        assert_eq!(animation.current_offset(base_time).x, 0.0);
        assert!((animation.current_offset(base_time).y - (-30.0)).abs() < 1e-9);

        // Sampling with a timestamp earlier than start_time does not panic or corrupt state.
        let earlier_time = base_time - Duration::from_millis(50);
        let earlier_sample = animation.sample(earlier_time);
        assert!(earlier_sample.is_active);
        assert!((earlier_sample.offset.y - (-30.0)).abs() < 1e-9);

        // Two calls at the exact same timestamp (dt == 0) accumulate cleanly.
        animation.animate_delta(
            point(0.0, 3.0),
            ScrollAnimationKind::MouseWheel,
            standard_viewport(),
            base_time,
        );
        assert!(animation.current_offset(base_time).y.is_finite());
        assert!(animation.current_velocity(base_time).y.is_finite());

        // Far-future timestamp settles cleanly.
        let far_future = base_time + Duration::from_secs(3600);
        assert!(!animation.is_active_at(far_future));
        let settled = animation.sample(far_future);
        assert!(!settled.is_active);
        assert_eq!(settled.offset, point(0.0, 0.0));
    }
}
