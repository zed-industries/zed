use gpui::{Axis, Point, point};
use std::time::{Duration, Instant};

const MOUSE_WHEEL_BASE_DURATION_MS: f64 = 130.0;
const MOUSE_WHEEL_DISTANCE_SCALE_MS: f64 = 9.0;
const MOUSE_WHEEL_MIN_DURATION_MS: f64 = 135.0;
const MOUSE_WHEEL_MAX_DURATION_MS: f64 = 160.0;

const MOUSE_WHEEL_RETARGET_BASE_DURATION_MS: f64 = 110.0;
const MOUSE_WHEEL_RETARGET_DISTANCE_SCALE_MS: f64 = 6.0;
const MOUSE_WHEEL_RETARGET_MIN_DURATION_MS: f64 = 115.0;
const MOUSE_WHEEL_RETARGET_MAX_DURATION_MS: f64 = 135.0;

const KEYBOARD_BASE_DURATION_MS: f64 = 150.0;
const KEYBOARD_DISTANCE_SCALE_MS: f64 = 14.0;
const KEYBOARD_MIN_DURATION_MS: f64 = 155.0;
const KEYBOARD_MAX_DURATION_MS: f64 = 220.0;

const SETTLE_EPSILON: f64 = 0.005;
const MIN_ANIMATION_DURATION_SECONDS: f64 = 1e-4;
const MIN_CLAMP_VIEWPORT_EXTENT: f64 = 20.0;
const MAX_ANIMATED_VIEWPORT_MULTIPLIER: f64 = 1.5;

const BEZIER_SOLVE_EPSILON: f64 = 1e-9;
const BEZIER_DERIVATIVE_EPSILON: f64 = 1e-12;

// CSS `ease` curve matching Chromium's ScrollOffsetAnimationCurve from rest:
// gentle 0.4 start slope avoids dumping most of a short wheel click into the first 1-2 frames,
// smoothly accelerates mid-scroll, and decelerates to 0.0 slope at arrival.
const EASE_CURVE: CubicBezier = CubicBezier::new(0.25, 0.1, 0.25, 1.0);

// A cubic Hermite curve p(u) = (1 - u)^2 * (p0 + (2*p0 + m0)*u) with p(1) = p'(1) = 0
// stays strictly monotonic and never overshoots 0 iff -m0 / p0 <= 3.0.
const MAX_SAME_DIRECTION_SLOPE: f64 = 3.0;

// Bounds reverse-direction velocity so high-speed reversals decelerate smoothly
// without drifting excessively in the previous direction (at most ~10.2% of start_offset).
const MAX_REVERSE_SLOPE: f64 = 1.5;

#[derive(Clone, Copy, Debug, PartialEq)]
struct CubicBezier {
    x_cubic: f64,
    x_quadratic: f64,
    x_linear: f64,
    y_cubic: f64,
    y_quadratic: f64,
    y_linear: f64,
}

impl CubicBezier {
    const fn new(control_x1: f64, control_y1: f64, control_x2: f64, control_y2: f64) -> Self {
        let x_linear = 3.0 * control_x1;
        let x_quadratic = 3.0 * (control_x2 - control_x1) - x_linear;
        let x_cubic = 1.0 - x_linear - x_quadratic;

        let y_linear = 3.0 * control_y1;
        let y_quadratic = 3.0 * (control_y2 - control_y1) - y_linear;
        let y_cubic = 1.0 - y_linear - y_quadratic;

        Self {
            x_cubic,
            x_quadratic,
            x_linear,
            y_cubic,
            y_quadratic,
            y_linear,
        }
    }

    fn sample_x(self, parameter: f64) -> f64 {
        ((self.x_cubic * parameter + self.x_quadratic) * parameter + self.x_linear) * parameter
    }

    fn sample_x_derivative(self, parameter: f64) -> f64 {
        (3.0 * self.x_cubic * parameter + 2.0 * self.x_quadratic) * parameter + self.x_linear
    }

    fn sample_y(self, parameter: f64) -> f64 {
        ((self.y_cubic * parameter + self.y_quadratic) * parameter + self.y_linear) * parameter
    }

    fn sample_y_derivative(self, parameter: f64) -> f64 {
        (3.0 * self.y_cubic * parameter + 2.0 * self.y_quadratic) * parameter + self.y_linear
    }

    fn solve_parameter_for_x(self, target_x: f64) -> f64 {
        if target_x <= 0.0 {
            return 0.0;
        }
        if target_x >= 1.0 {
            return 1.0;
        }

        let mut parameter = target_x;
        for _ in 0..8 {
            let error = self.sample_x(parameter) - target_x;
            if error.abs() < BEZIER_SOLVE_EPSILON {
                return parameter;
            }
            let x_derivative = self.sample_x_derivative(parameter);
            if x_derivative.abs() < BEZIER_DERIVATIVE_EPSILON {
                break;
            }
            let next_parameter = parameter - error / x_derivative;
            if !(0.0..=1.0).contains(&next_parameter) {
                break;
            }
            parameter = next_parameter;
        }

        let mut low = 0.0;
        let mut high = 1.0;
        parameter = target_x;
        for _ in 0..64 {
            let sampled_x = self.sample_x(parameter);
            let error = sampled_x - target_x;
            if error.abs() < BEZIER_SOLVE_EPSILON || (high - low) < BEZIER_SOLVE_EPSILON {
                return parameter;
            }
            if sampled_x < target_x {
                low = parameter;
            } else {
                high = parameter;
            }
            parameter = 0.5 * (low + high);
        }

        parameter
    }

    fn evaluate(self, progress: f64) -> (f64, f64) {
        let parameter = self.solve_parameter_for_x(progress);
        let output_progress = self.sample_y(parameter);
        let x_derivative = self.sample_x_derivative(parameter);
        let output_slope = if x_derivative.abs() > BEZIER_DERIVATIVE_EPSILON {
            self.sample_y_derivative(parameter) / x_derivative
        } else {
            0.0
        };
        (output_progress, output_slope)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollAnimationKind {
    MouseWheel,
    Keyboard,
}

impl ScrollAnimationKind {
    pub(crate) fn duration_for_distance(self, distance: f64) -> Duration {
        let safe_distance = if distance.is_finite() && distance > 0.0 {
            distance
        } else {
            0.0
        };
        let duration_ms = match self {
            Self::MouseWheel => (MOUSE_WHEEL_BASE_DURATION_MS
                + MOUSE_WHEEL_DISTANCE_SCALE_MS * safe_distance.sqrt())
            .clamp(MOUSE_WHEEL_MIN_DURATION_MS, MOUSE_WHEEL_MAX_DURATION_MS),
            Self::Keyboard => (KEYBOARD_BASE_DURATION_MS
                + KEYBOARD_DISTANCE_SCALE_MS * safe_distance.sqrt())
            .clamp(KEYBOARD_MIN_DURATION_MS, KEYBOARD_MAX_DURATION_MS),
        };
        Duration::from_secs_f64(duration_ms / 1000.0)
    }

    fn same_direction_retarget_duration(self, distance: f64) -> Duration {
        match self {
            Self::MouseWheel => {
                let safe_distance = if distance.is_finite() && distance > 0.0 {
                    distance
                } else {
                    0.0
                };
                let duration_ms = (MOUSE_WHEEL_RETARGET_BASE_DURATION_MS
                    + MOUSE_WHEEL_RETARGET_DISTANCE_SCALE_MS * safe_distance.sqrt())
                .clamp(
                    MOUSE_WHEEL_RETARGET_MIN_DURATION_MS,
                    MOUSE_WHEEL_RETARGET_MAX_DURATION_MS,
                );
                Duration::from_secs_f64(duration_ms / 1000.0)
            }
            Self::Keyboard => self.duration_for_distance(distance),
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
enum AxisCurve {
    Ease,
    Hermite { initial_slope: f64 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct AxisAnimation {
    start_time: Instant,
    duration_seconds: f64,
    start_offset: f64,
    curve: AxisCurve,
}

impl AxisAnimation {
    fn evaluate(&self, now: Instant) -> AxisEvaluation {
        if !self.duration_seconds.is_finite()
            || self.duration_seconds < MIN_ANIMATION_DURATION_SECONDS
            || !self.start_offset.is_finite()
        {
            return AxisEvaluation::SETTLED;
        }
        if let AxisCurve::Hermite { initial_slope } = self.curve
            && !initial_slope.is_finite()
        {
            return AxisEvaluation::SETTLED;
        }

        let elapsed_seconds = now
            .checked_duration_since(self.start_time)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64());

        if !elapsed_seconds.is_finite() || elapsed_seconds >= self.duration_seconds {
            return AxisEvaluation::SETTLED;
        }

        let progress = (elapsed_seconds / self.duration_seconds).clamp(0.0, 1.0);
        let (offset, velocity) = match self.curve {
            AxisCurve::Ease => {
                let (curve_progress, curve_slope) = EASE_CURVE.evaluate(progress);
                let offset = self.start_offset * (1.0 - curve_progress);
                let velocity = -self.start_offset * curve_slope / self.duration_seconds;
                (offset, velocity)
            }
            AxisCurve::Hermite { initial_slope } => {
                let remaining = 1.0 - progress;
                let cubic_coefficient = 2.0 * self.start_offset + initial_slope;
                let offset =
                    remaining * remaining * (self.start_offset + cubic_coefficient * progress);
                let slope = remaining * (initial_slope - 3.0 * cubic_coefficient * progress);
                let velocity = slope / self.duration_seconds;
                (offset, velocity)
            }
        };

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

        animate_axis(
            &mut self.horizontal,
            target_delta.x,
            max_distance.x,
            kind,
            now,
        );
        animate_axis(
            &mut self.vertical,
            target_delta.y,
            max_distance.y,
            kind,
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
    kind: ScrollAnimationKind,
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
    let base_duration_seconds = kind.duration_for_distance(start_offset.abs()).as_secs_f64();

    if !previous.is_active || is_huge_jump {
        *axis = Some(AxisAnimation {
            start_time: now,
            duration_seconds: base_duration_seconds,
            start_offset,
            curve: AxisCurve::Ease,
        });
        return;
    }

    let velocity = previous.velocity;
    let direction_product = velocity * start_offset;

    if direction_product < 0.0 {
        // Current velocity already moves visual_offset toward 0.0 (same scroll direction).
        // Use a tighter retarget duration for continuous wheel spins and shorten further
        // when speed would otherwise exceed the monotonic slope ceiling.
        let retarget_duration_seconds = kind
            .same_direction_retarget_duration(start_offset.abs())
            .as_secs_f64();
        let max_velocity_for_duration =
            MAX_SAME_DIRECTION_SLOPE * start_offset.abs() / retarget_duration_seconds;
        if velocity.abs() > max_velocity_for_duration {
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
                curve: AxisCurve::Hermite {
                    initial_slope: -MAX_SAME_DIRECTION_SLOPE * start_offset,
                },
            });
        } else {
            *axis = Some(AxisAnimation {
                start_time: now,
                duration_seconds: retarget_duration_seconds,
                start_offset,
                curve: AxisCurve::Hermite {
                    initial_slope: velocity * retarget_duration_seconds,
                },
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
            curve: AxisCurve::Hermite { initial_slope },
        });
    } else {
        *axis = Some(AxisAnimation {
            start_time: now,
            duration_seconds: base_duration_seconds,
            start_offset,
            curve: AxisCurve::Ease,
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
    fn ease_bezier_endpoints_slopes_and_analytical_derivative() {
        let (start_y, start_slope) = EASE_CURVE.evaluate(0.0);
        assert!((start_y - 0.0).abs() < 1e-12);
        assert!((start_slope - 0.4).abs() < 1e-9);

        let (end_y, end_slope) = EASE_CURVE.evaluate(1.0);
        assert!((end_y - 1.0).abs() < 1e-12);
        assert!(end_slope.abs() < 1e-9);

        // Verify analytical dy/dx matches central finite difference across the curve.
        let step = 1e-6;
        for index in 1..20 {
            let progress = index as f64 / 20.0;
            let (_, analytical_slope) = EASE_CURVE.evaluate(progress);
            let (before_y, _) = EASE_CURVE.evaluate(progress - step);
            let (after_y, _) = EASE_CURVE.evaluate(progress + step);
            let numerical_slope = (after_y - before_y) / (2.0 * step);
            assert!(
                (analytical_slope - numerical_slope).abs() < 1e-5,
                "slope mismatch at progress={progress}: analytical={analytical_slope}, numerical={numerical_slope}"
            );
        }
    }

    #[test]
    fn distance_based_duration_scaling() {
        let wheel_tiny = ScrollAnimationKind::MouseWheel
            .duration_for_distance(0.1)
            .as_secs_f64()
            * 1000.0;
        assert!((wheel_tiny - 135.0).abs() < 1e-6);

        let wheel_notch = ScrollAnimationKind::MouseWheel
            .duration_for_distance(3.0)
            .as_secs_f64()
            * 1000.0;
        let expected_notch = 130.0 + 9.0 * 3.0_f64.sqrt();
        assert!((wheel_notch - expected_notch).abs() < 1e-6);

        let wheel_large = ScrollAnimationKind::MouseWheel
            .duration_for_distance(50.0)
            .as_secs_f64()
            * 1000.0;
        assert!((wheel_large - 160.0).abs() < 1e-6);

        let wheel_retarget_tiny = ScrollAnimationKind::MouseWheel
            .same_direction_retarget_duration(0.1)
            .as_secs_f64()
            * 1000.0;
        assert!((wheel_retarget_tiny - 115.0).abs() < 1e-6);

        let wheel_retarget_large = ScrollAnimationKind::MouseWheel
            .same_direction_retarget_duration(50.0)
            .as_secs_f64()
            * 1000.0;
        assert!((wheel_retarget_large - 135.0).abs() < 1e-6);

        let keyboard_single = ScrollAnimationKind::Keyboard
            .duration_for_distance(1.0)
            .as_secs_f64()
            * 1000.0;
        assert!((keyboard_single - 164.0).abs() < 1e-6);

        let keyboard_half_page = ScrollAnimationKind::Keyboard
            .duration_for_distance(20.0)
            .as_secs_f64()
            * 1000.0;
        let expected_half_page = 150.0 + 14.0 * 20.0_f64.sqrt();
        assert!((keyboard_half_page - expected_half_page).abs() < 1e-6);

        let keyboard_full_page = ScrollAnimationKind::Keyboard
            .duration_for_distance(60.0)
            .as_secs_f64()
            * 1000.0;
        assert!((keyboard_full_page - 220.0).abs() < 1e-6);
    }

    #[test]
    fn mouse_wheel_gentle_start_monotonicity_and_arrival() {
        let start_time = Instant::now();
        let mut animation = ScrollAnimation::new();
        let target_delta = 3.0;
        let expected_duration = ScrollAnimationKind::MouseWheel.duration_for_distance(target_delta);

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

        // First 60fps frame (16.7ms) must move gently (< 30% of total distance, avoiding a jump).
        let first_frame = animation.sample(start_time + Duration::from_micros(16_700));
        assert!(first_frame.is_active);
        let first_frame_progress = (target_delta + first_frame.offset.y) / target_delta;
        assert!(
            first_frame_progress > 0.05 && first_frame_progress < 0.30,
            "expected gentle first-frame progress in (5%, 30%), got {:.1}%",
            first_frame_progress * 100.0
        );

        let mut previous_offset = first_frame.offset.y;
        for elapsed_ms in (24..=144).step_by(8) {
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

        let end_sample = animation.sample(start_time + expected_duration);
        assert!(!end_sample.is_active);
        assert_eq!(end_sample.offset, point(0.0, 0.0));
        assert!(!animation.is_active());
    }

    #[test]
    fn keyboard_monotonicity_and_scaled_duration() {
        let start_time = Instant::now();
        let mut animation = ScrollAnimation::new();
        let target_delta: f64 = -20.0;
        let expected_duration =
            ScrollAnimationKind::Keyboard.duration_for_distance(target_delta.abs());

        animation.animate_delta(
            point(0.0, target_delta),
            ScrollAnimationKind::Keyboard,
            standard_viewport(),
            start_time,
        );

        let initial_sample = animation.sample(start_time);
        assert!(initial_sample.is_active);
        assert!((initial_sample.offset.y - 20.0).abs() < 1e-9);

        // Still active at 130ms since a 20-line keyboard jump scales to ~213ms.
        let mid_sample = animation.sample(start_time + Duration::from_millis(130));
        assert!(mid_sample.is_active);
        assert!(mid_sample.offset.y > 0.0);

        let mut previous_offset = mid_sample.offset.y;
        for elapsed_ms in (138..=210).step_by(8) {
            let sample = animation.sample(start_time + Duration::from_millis(elapsed_ms));
            assert!(sample.offset.y <= previous_offset);
            assert!(sample.offset.y >= 0.0);
            previous_offset = sample.offset.y;
        }

        let end_sample = animation.sample(start_time + expected_duration);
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

        // First retarget: Ease -> Hermite at 50ms.
        let first_retarget_time = start_time + Duration::from_millis(50);
        let visual_before_first =
            logical_target_y + animation.current_offset(first_retarget_time).y;
        let velocity_before_first = animation.current_velocity(first_retarget_time).y;
        assert!(velocity_before_first > 0.0);

        logical_target_y += 3.0;
        animation.animate_delta(
            point(0.0, 3.0),
            ScrollAnimationKind::MouseWheel,
            standard_viewport(),
            first_retarget_time,
        );

        let visual_after_first = logical_target_y + animation.current_offset(first_retarget_time).y;
        let velocity_after_first = animation.current_velocity(first_retarget_time).y;
        assert!(
            (visual_after_first - visual_before_first).abs() < 1e-9,
            "visual position jumped on first retarget: {visual_before_first} -> {visual_after_first}"
        );
        assert!(
            (velocity_after_first - velocity_before_first).abs() < 1e-9,
            "velocity dropped on first retarget: {velocity_before_first} -> {velocity_after_first}"
        );

        // Second retarget: Hermite -> Hermite at 100ms.
        let second_retarget_time = first_retarget_time + Duration::from_millis(50);
        let visual_before_second =
            logical_target_y + animation.current_offset(second_retarget_time).y;
        let velocity_before_second = animation.current_velocity(second_retarget_time).y;
        assert!(velocity_before_second > 0.0);

        logical_target_y += 3.0;
        animation.animate_delta(
            point(0.0, 3.0),
            ScrollAnimationKind::MouseWheel,
            standard_viewport(),
            second_retarget_time,
        );

        let visual_after_second =
            logical_target_y + animation.current_offset(second_retarget_time).y;
        let velocity_after_second = animation.current_velocity(second_retarget_time).y;
        assert!((visual_after_second - visual_before_second).abs() < 1e-9);
        assert!((velocity_after_second - velocity_before_second).abs() < 1e-9);

        let mut previous_visual = visual_after_second;
        for step_ms in (8..=136).step_by(8) {
            let sample = animation.sample(second_retarget_time + Duration::from_millis(step_ms));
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

        let settled = animation.sample(
            second_retarget_time
                + Duration::from_millis(MOUSE_WHEEL_RETARGET_MAX_DURATION_MS as u64),
        );
        assert!(!settled.is_active);
        assert_eq!(settled.offset.y, 0.0);
    }

    #[test]
    fn rapid_wheel_spin_maintains_velocity_and_settles_crisply() {
        let start_time = Instant::now();
        let mut animation = ScrollAnimation::new();
        let mut logical_target_y = 0.0;
        let tick_interval = Duration::from_millis(16);
        let tick_count = 10;

        let mut previous_tick_velocity = 0.0;
        let mut last_tick_time = start_time;

        for tick_index in 0..tick_count {
            let now = start_time + tick_interval * tick_index;
            last_tick_time = now;
            let velocity_before = animation.current_velocity(now).y;

            logical_target_y += 3.0;
            animation.animate_delta(
                point(0.0, 3.0),
                ScrollAnimationKind::MouseWheel,
                standard_viewport(),
                now,
            );

            let velocity_after = animation.current_velocity(now).y;
            if tick_index > 0 {
                assert!(
                    (velocity_after - velocity_before).abs() < 1e-9,
                    "velocity discontinuity on tick {tick_index}: {velocity_before} -> {velocity_after}"
                );
                assert!(
                    velocity_after >= previous_tick_velocity * 0.9,
                    "velocity collapsed mid-spin on tick {tick_index}: {previous_tick_velocity} -> {velocity_after}"
                );
            }
            previous_tick_velocity = velocity_after;
        }

        // After a full wheel rotation, settle tail must be crisp (<= 135ms after last tick)
        // with strictly monotonic approach and zero overshoot.
        let mut previous_visual = logical_target_y + animation.current_offset(last_tick_time).y;
        for step_ms in (8..=136).step_by(8) {
            let sample = animation.sample(last_tick_time + Duration::from_millis(step_ms));
            let visual = logical_target_y + sample.offset.y;
            assert!(visual >= previous_visual - 1e-9);
            assert!(visual <= logical_target_y + 1e-9);
            previous_visual = visual;
        }

        let settled = animation.sample(
            last_tick_time + Duration::from_millis(MOUSE_WHEEL_RETARGET_MAX_DURATION_MS as u64),
        );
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

        // Near peak speed (~40ms into a 160ms ease over 30 lines), velocity is very high.
        // Pulling logical target back to leave ~2 lines in the same direction forces
        // duration shortening so the curve preserves velocity without overshooting.
        let retarget_time = start_time + Duration::from_millis(40);
        let offset_before = animation.current_offset(retarget_time).y;
        let visual_before = logical_target_y + offset_before;
        let velocity_before = animation.current_velocity(retarget_time).y;
        assert!(velocity_before > 100.0);

        let pull_back = offset_before + 2.0;
        logical_target_y += pull_back;
        animation.animate_delta(
            point(0.0, pull_back),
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
        for step_ms in 1..=60 {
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

        let reverse_time = start_time + Duration::from_millis(70);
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

        for step_ms in (5..=300).step_by(5) {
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

        let settled =
            animation.sample(reverse_time + Duration::from_millis(KEYBOARD_MAX_DURATION_MS as u64));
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

        let reverse_time = start_time + Duration::from_millis(50);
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

        let mid_time = start_time + Duration::from_millis(60);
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

        let settled_time = start_time + Duration::from_millis(300);
        let settled_sample = animation.sample(settled_time);
        assert!(!settled_sample.is_active);
        assert_eq!(settled_sample.offset, point(0.0, 0.0));

        // Second animation after explicit sample() starts fresh on CSS ease (0.4 start slope).
        let second_start = start_time + Duration::from_millis(400);
        animation.animate_delta(
            point(0.0, 4.0),
            ScrollAnimationKind::MouseWheel,
            standard_viewport(),
            second_start,
        );
        let second_duration = ScrollAnimationKind::MouseWheel
            .duration_for_distance(4.0)
            .as_secs_f64();
        let expected_fresh_velocity = 0.4 * 4.0 / second_duration;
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
        let third_duration = ScrollAnimationKind::Keyboard.duration_for_distance(6.0);
        assert!((animation.current_offset(third_start).y - 6.0).abs() < 1e-9);
        let (expected_half_progress, _) = EASE_CURVE.evaluate(0.5);
        let third_halfway = animation
            .sample(third_start + third_duration.div_f64(2.0))
            .offset
            .y;
        assert!((third_halfway - 6.0 * (1.0 - expected_half_progress)).abs() < 1e-9);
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
        let vertical_duration = ScrollAnimationKind::Keyboard.duration_for_distance(12.0);

        let horizontal_start = start_time + Duration::from_millis(120);
        let vertical_offset_before = animation.current_offset(horizontal_start).y;
        let vertical_velocity_before = animation.current_velocity(horizontal_start).y;

        animation.animate_delta(
            point(10.0, 0.0),
            ScrollAnimationKind::MouseWheel,
            standard_viewport(),
            horizontal_start,
        );
        let horizontal_duration = ScrollAnimationKind::MouseWheel.duration_for_distance(10.0);

        assert!(
            (animation.current_offset(horizontal_start).y - vertical_offset_before).abs() < 1e-9
        );
        assert!(
            (animation.current_velocity(horizontal_start).y - vertical_velocity_before).abs()
                < 1e-9
        );
        assert!((animation.current_offset(horizontal_start).x - (-10.0)).abs() < 1e-9);

        // When vertical finishes (~246ms), horizontal still has ~119ms remaining.
        let at_vertical_end = start_time + vertical_duration;
        let sample = animation.sample(at_vertical_end);
        assert!(sample.is_active);
        assert_eq!(sample.offset.y, 0.0);
        assert!(sample.offset.x < 0.0);

        // When horizontal finishes, both axes are settled.
        let at_horizontal_end = horizontal_start + horizontal_duration;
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
