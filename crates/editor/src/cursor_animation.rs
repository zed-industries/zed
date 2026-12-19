// Cursor animation physics adapted from vscode-neovide-cursor:
// https://github.com/LengineerC/vscode-neovide-cursor
//
// Copyright (c) 2025 LengineerC
// Licensed under the MIT License:
// https://github.com/LengineerC/vscode-neovide-cursor/blob/main/LICENSE

use collections::HashMap;
use gpui::{Bounds, Edges, Pixels, Point, point, px, size};
use std::ops::Range;
use std::time::{Duration, Instant};

const MAX_FRAME_DURATION: Duration = Duration::from_millis(33);
const SPRING_RESET_EPSILON: f32 = 0.001;
const SPRING_ACTIVE_EPSILON: f32 = 0.01;
const CORNER_ACTIVE_DISTANCE: f32 = 0.5;
const GEOMETRY_EPSILON: f32 = 0.01;
const SHORT_MOVE_THRESHOLD: f32 = 8.0;
const LEADING_SNAP_THRESHOLD: f32 = 0.5;
const SNAP_ANIMATION_LENGTH_SECONDS: f32 = 0.02;
const ANIMATION_RESET_THRESHOLD_SECONDS: f32 = 0.075;
const MAX_TRAIL_DISTANCE_FACTOR: f32 = 100.0;
const RANK_TRAIL_FACTORS: [f32; 4] = [1.0, 0.9, 0.5, 0.3];
const ANIMATION_LENGTH_SECONDS: f32 = 0.125;
const SHORT_ANIMATION_LENGTH_SECONDS: f32 = 0.05;
const TRAIL_SIZE: f32 = 1.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum AnimatedCursor {
    Trail([Point<Pixels>; 4]),
    Rectangle(Bounds<Pixels>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LogicalCursorPosition {
    pub row: u32,
    pub column: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CursorViewport {
    content_origin: Point<Pixels>,
    text_bounds: Bounds<Pixels>,
    insets: Edges<Pixels>,
    reentry_insets: Edges<Pixels>,
    clip_bounds: Bounds<Pixels>,
    scroll_position: Point<f64>,
    scroll_pixel_position: Point<f64>,
    line_height: Pixels,
    em_advance: Pixels,
}

impl CursorViewport {
    pub(crate) fn new(
        content_origin: Point<Pixels>,
        text_bounds: Bounds<Pixels>,
        insets: Edges<Pixels>,
        clip_bounds: Bounds<Pixels>,
        scroll_position: Point<f64>,
        scroll_pixel_position: Point<f64>,
        line_height: Pixels,
        em_advance: Pixels,
    ) -> Self {
        Self {
            content_origin,
            text_bounds,
            insets,
            reentry_insets: Edges::default(),
            clip_bounds,
            scroll_position,
            scroll_pixel_position,
            line_height,
            em_advance,
        }
    }

    pub(crate) fn with_reentry_vertical_insets(mut self, top: Pixels, bottom: Pixels) -> Self {
        self.reentry_insets.top = top;
        self.reentry_insets.bottom = bottom;
        self
    }

    fn is_finite(self) -> bool {
        f32::from(self.content_origin.x).is_finite()
            && f32::from(self.content_origin.y).is_finite()
            && f32::from(self.text_bounds.origin.x).is_finite()
            && f32::from(self.text_bounds.origin.y).is_finite()
            && f32::from(self.text_bounds.size.width).is_finite()
            && f32::from(self.text_bounds.size.height).is_finite()
            && f32::from(self.insets.top).is_finite()
            && f32::from(self.insets.right).is_finite()
            && f32::from(self.insets.bottom).is_finite()
            && f32::from(self.insets.left).is_finite()
            && f32::from(self.reentry_insets.top).is_finite()
            && f32::from(self.reentry_insets.right).is_finite()
            && f32::from(self.reentry_insets.bottom).is_finite()
            && f32::from(self.reentry_insets.left).is_finite()
            && f32::from(self.clip_bounds.origin.x).is_finite()
            && f32::from(self.clip_bounds.origin.y).is_finite()
            && f32::from(self.clip_bounds.size.width).is_finite()
            && f32::from(self.clip_bounds.size.height).is_finite()
            && self.scroll_position.x.is_finite()
            && self.scroll_position.y.is_finite()
            && self.scroll_pixel_position.x.is_finite()
            && self.scroll_pixel_position.y.is_finite()
            && f32::from(self.line_height).is_finite()
            && f32::from(self.em_advance).is_finite()
    }

    fn has_same_layout(self, other: Self) -> bool {
        self.content_origin == other.content_origin
            && self.text_bounds == other.text_bounds
            && self.line_height == other.line_height
            && self.em_advance == other.em_advance
    }

    fn visible_bounds_with_insets(self, insets: Edges<Pixels>) -> Bounds<Pixels> {
        let left_inset = insets
            .left
            .max(Pixels::ZERO)
            .min(self.text_bounds.size.width);
        let right_inset = insets
            .right
            .max(Pixels::ZERO)
            .min(self.text_bounds.size.width - left_inset);
        let top_inset = insets
            .top
            .max(Pixels::ZERO)
            .min(self.text_bounds.size.height);
        let bottom_inset = insets
            .bottom
            .max(Pixels::ZERO)
            .min(self.text_bounds.size.height - top_inset);
        Bounds {
            origin: point(
                self.text_bounds.origin.x + left_inset,
                self.text_bounds.origin.y + top_inset,
            ),
            size: size(
                self.text_bounds.size.width - left_inset - right_inset,
                self.text_bounds.size.height - top_inset - bottom_inset,
            ),
        }
        .intersect(&self.clip_bounds)
    }

    fn visible_text_bounds(self) -> Bounds<Pixels> {
        self.visible_bounds_with_insets(self.insets)
    }

    fn reentry_text_bounds(self) -> Bounds<Pixels> {
        self.visible_bounds_with_insets(Edges {
            top: self.insets.top.max(self.reentry_insets.top),
            right: self.insets.right.max(self.reentry_insets.right),
            bottom: self.insets.bottom.max(self.reentry_insets.bottom),
            left: self.insets.left.max(self.reentry_insets.left),
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct AnimationPoint {
    x: f32,
    y: f32,
}

impl AnimationPoint {
    fn length(self) -> f32 {
        self.x.hypot(self.y)
    }

    fn normalized(self) -> Self {
        let length = self.length();
        if length == 0.0 || !length.is_finite() {
            return Self::default();
        }

        Self {
            x: self.x / length,
            y: self.y / length,
        }
    }

    fn is_finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite()
    }
}

impl std::ops::Add for AnimationPoint {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            x: self.x + other.x,
            y: self.y + other.y,
        }
    }
}

impl std::ops::Sub for AnimationPoint {
    type Output = Self;

    fn sub(self, other: Self) -> Self {
        Self {
            x: self.x - other.x,
            y: self.y - other.y,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct CursorGeometry {
    origin: AnimationPoint,
    width: f32,
    height: f32,
}

impl CursorGeometry {
    fn from_bounds(bounds: Bounds<Pixels>) -> Self {
        Self {
            origin: AnimationPoint {
                x: bounds.origin.x.into(),
                y: bounds.origin.y.into(),
            },
            width: bounds.size.width.into(),
            height: bounds.size.height.into(),
        }
    }

    fn to_bounds(self) -> Bounds<Pixels> {
        Bounds {
            origin: point(px(self.origin.x), px(self.origin.y)),
            size: size(px(self.width), px(self.height)),
        }
    }

    fn center(self) -> AnimationPoint {
        AnimationPoint {
            x: self.origin.x + self.width / 2.0,
            y: self.origin.y + self.height / 2.0,
        }
    }

    fn is_finite(self) -> bool {
        self.origin.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width > 0.0
            && self.height > 0.0
    }

    fn has_same_size(self, other: Self) -> bool {
        nearly_equal(self.width, other.width) && nearly_equal(self.height, other.height)
    }

    fn has_same_origin(self, other: Self) -> bool {
        nearly_equal(self.origin.x, other.origin.x) && nearly_equal(self.origin.y, other.origin.y)
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct DampedSpringAnimation {
    position: f32,
    velocity: f32,
}

impl DampedSpringAnimation {
    fn update(&mut self, elapsed_seconds: f32, animation_length: f32) -> bool {
        if !elapsed_seconds.is_finite()
            || elapsed_seconds < 0.0
            || !animation_length.is_finite()
            || animation_length <= elapsed_seconds
            || self.position.abs() < SPRING_RESET_EPSILON
        {
            self.reset();
            return false;
        }

        if elapsed_seconds == 0.0 {
            return self.position.abs() >= SPRING_ACTIVE_EPSILON;
        }

        let angular_frequency = 4.0 / animation_length;
        let initial_position = self.position;
        let combined_velocity = self.position * angular_frequency + self.velocity;
        let decay = (-angular_frequency * elapsed_seconds).exp();
        self.position = (initial_position + combined_velocity * elapsed_seconds) * decay;
        self.velocity = decay
            * (-initial_position * angular_frequency
                - combined_velocity * elapsed_seconds * angular_frequency
                + combined_velocity);

        if !self.position.is_finite()
            || !self.velocity.is_finite()
            || self.position.abs() < SPRING_RESET_EPSILON
        {
            self.reset();
            return false;
        }

        self.position.abs() >= SPRING_ACTIVE_EPSILON
    }

    fn reset(&mut self) {
        self.position = 0.0;
        self.velocity = 0.0;
    }
}

#[derive(Clone, Copy, Debug)]
struct Corner {
    relative_position: AnimationPoint,
    current_position: AnimationPoint,
    target_position: AnimationPoint,
    horizontal_animation: DampedSpringAnimation,
    vertical_animation: DampedSpringAnimation,
    animation_length: f32,
}

impl Corner {
    fn new(relative_position: AnimationPoint) -> Self {
        Self {
            relative_position,
            current_position: AnimationPoint::default(),
            target_position: AnimationPoint::default(),
            horizontal_animation: DampedSpringAnimation::default(),
            vertical_animation: DampedSpringAnimation::default(),
            animation_length: 0.0,
        }
    }

    fn destination(self, geometry: CursorGeometry) -> AnimationPoint {
        let center = geometry.center();
        AnimationPoint {
            x: center.x + self.relative_position.x * geometry.width,
            y: center.y + self.relative_position.y * geometry.height,
        }
    }

    fn direction_alignment(self, geometry: CursorGeometry) -> f32 {
        let travel_direction = (self.destination(geometry) - self.current_position).normalized();
        let corner_direction = self.relative_position.normalized();
        travel_direction.x * corner_direction.x + travel_direction.y * corner_direction.y
    }

    fn snap(&mut self, geometry: CursorGeometry) {
        let destination = self.destination(geometry);
        self.current_position = destination;
        self.target_position = destination;
        self.horizontal_animation.reset();
        self.vertical_animation.reset();
    }

    fn retarget(&mut self, geometry: CursorGeometry, rank: usize) {
        let destination = self.destination(geometry);
        let horizontal_jump =
            (destination.x - self.target_position.x) / geometry.width.max(f32::EPSILON);
        let vertical_jump =
            (destination.y - self.target_position.y) / geometry.height.max(f32::EPSILON);
        let normalized_jump = AnimationPoint {
            x: horizontal_jump,
            y: vertical_jump,
        }
        .normalized();
        let corner_direction = self.relative_position.normalized();
        let leading_alignment =
            normalized_jump.x * corner_direction.x + normalized_jump.y * corner_direction.y;
        let base_animation_length = base_animation_length(horizontal_jump, vertical_jump);
        let reference_animation_length = if leading_alignment > LEADING_SNAP_THRESHOLD {
            SNAP_ANIMATION_LENGTH_SECONDS
        } else {
            base_animation_length * RANK_TRAIL_FACTORS[rank.min(3)]
        };
        self.animation_length = base_animation_length
            + (reference_animation_length - base_animation_length) * TRAIL_SIZE;

        if self.animation_length > ANIMATION_RESET_THRESHOLD_SECONDS {
            self.horizontal_animation.reset();
            self.vertical_animation.reset();
        }

        self.target_position = destination;
        self.horizontal_animation.position = destination.x - self.current_position.x;
        self.vertical_animation.position = destination.y - self.current_position.y;
    }

    fn update(&mut self, elapsed_seconds: f32, max_trail_distance: f32) -> bool {
        self.horizontal_animation
            .update(elapsed_seconds, self.animation_length);
        self.vertical_animation
            .update(elapsed_seconds, self.animation_length);
        self.horizontal_animation.position = self
            .horizontal_animation
            .position
            .clamp(-max_trail_distance, max_trail_distance);
        self.vertical_animation.position = self
            .vertical_animation
            .position
            .clamp(-max_trail_distance, max_trail_distance);
        self.current_position = AnimationPoint {
            x: self.target_position.x - self.horizontal_animation.position,
            y: self.target_position.y - self.vertical_animation.position,
        };
        self.horizontal_animation.position.abs() > CORNER_ACTIVE_DISTANCE
            || self.vertical_animation.position.abs() > CORNER_ACTIVE_DISTANCE
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct RectangleAnimation {
    horizontal: DampedSpringAnimation,
    vertical: DampedSpringAnimation,
    width: DampedSpringAnimation,
    height: DampedSpringAnimation,
    animation_length: f32,
}

impl RectangleAnimation {
    fn reset(&mut self) {
        self.horizontal.reset();
        self.vertical.reset();
        self.width.reset();
        self.height.reset();
    }

    fn current_geometry(&self, target: CursorGeometry) -> CursorGeometry {
        if self.horizontal.position == 0.0
            && self.vertical.position == 0.0
            && self.width.position == 0.0
            && self.height.position == 0.0
        {
            return target;
        }
        let width = (target.width - self.width.position).max(f32::EPSILON);
        let height = (target.height - self.height.position).max(f32::EPSILON);
        let center = target.center();
        CursorGeometry {
            origin: AnimationPoint {
                x: center.x - self.horizontal.position - width / 2.0,
                y: center.y - self.vertical.position - height / 2.0,
            },
            width,
            height,
        }
    }

    fn constrain_to_viewport(
        &mut self,
        viewport: CursorViewport,
        target_geometry: CursorGeometry,
        inline_header_ranges: &[Range<Pixels>],
    ) {
        let current = self.current_geometry(target_geometry);
        let visible_bounds = viewport.visible_text_bounds();
        let reentry_bounds = viewport.reentry_text_bounds();
        constrain_axis(
            &mut self.horizontal,
            target_geometry.origin.x,
            target_geometry.width,
            current.width,
            f32::from(visible_bounds.left()),
            f32::from(visible_bounds.right()),
            f32::from(reentry_bounds.left()),
            f32::from(reentry_bounds.right()),
            &[],
        );
        constrain_axis(
            &mut self.vertical,
            target_geometry.origin.y,
            target_geometry.height,
            current.height,
            f32::from(visible_bounds.top()),
            f32::from(visible_bounds.bottom()),
            f32::from(reentry_bounds.top()),
            f32::from(reentry_bounds.bottom()),
            inline_header_ranges,
        );
    }

    fn retarget(
        &mut self,
        previous_geometry: CursorGeometry,
        geometry: CursorGeometry,
        viewport: CursorViewport,
        inline_header_ranges: &[Range<Pixels>],
    ) {
        let current = self.current_geometry(previous_geometry);
        let current_center = current.center();
        let previous_center = previous_geometry.center();
        let target_center = geometry.center();
        let horizontal_jump =
            (target_center.x - previous_center.x) / geometry.width.max(f32::EPSILON);
        let vertical_jump =
            (target_center.y - previous_center.y) / geometry.height.max(f32::EPSILON);
        self.animation_length = base_animation_length(horizontal_jump, vertical_jump);

        if self.animation_length > ANIMATION_RESET_THRESHOLD_SECONDS {
            self.reset();
        } else {
            // Reset size velocity when the target dimension changes so mid-flight reversals
            // stay monotonic between the current and target sizes and can never invert.
            if !nearly_equal(previous_geometry.width, geometry.width) {
                self.width.reset();
            }
            if !nearly_equal(previous_geometry.height, geometry.height) {
                self.height.reset();
            }
        }

        self.horizontal.position = target_center.x - current_center.x;
        self.vertical.position = target_center.y - current_center.y;
        self.width.position = geometry.width - current.width;
        self.height.position = geometry.height - current.height;
        self.constrain_to_viewport(viewport, geometry, inline_header_ranges);
    }

    fn is_active(&self) -> bool {
        self.horizontal.position.abs() + self.width.position.abs() * 0.5 > CORNER_ACTIVE_DISTANCE
            || self.vertical.position.abs() + self.height.position.abs() * 0.5
                > CORNER_ACTIVE_DISTANCE
    }

    fn update(
        &mut self,
        elapsed_seconds: f32,
        viewport: CursorViewport,
        target_geometry: CursorGeometry,
        inline_header_ranges: &[Range<Pixels>],
    ) -> bool {
        self.horizontal
            .update(elapsed_seconds, self.animation_length);
        self.vertical.update(elapsed_seconds, self.animation_length);
        self.width.update(elapsed_seconds, self.animation_length);
        self.height.update(elapsed_seconds, self.animation_length);
        if self.is_active() {
            self.constrain_to_viewport(viewport, target_geometry, inline_header_ranges);
        }
        self.is_active()
    }
}

fn origin_bounds(
    target_origin: f32,
    target_extent: f32,
    current_extent: f32,
    visible_min: f32,
    visible_max: f32,
) -> (f32, f32) {
    let target_max = target_origin + target_extent;
    let allowed_min = visible_min.min(target_origin);
    let allowed_max = visible_max.max(target_max);

    // Keep equal-width cursors unshifted on partially visible rows/columns while ensuring a
    // narrower animated cursor still overlaps the viewport whenever the target does.
    let lower = if target_max > visible_min {
        allowed_min.max((target_max - current_extent).min(visible_min))
    } else {
        allowed_min
    };
    let upper = if target_origin < visible_max {
        (allowed_max - current_extent).min(target_origin.max(visible_max - current_extent))
    } else {
        allowed_max - current_extent
    };

    (lower.min(upper), lower.max(upper))
}

fn constrain_axis(
    spring: &mut DampedSpringAnimation,
    target_origin: f32,
    target_extent: f32,
    current_extent: f32,
    visible_min: f32,
    visible_max: f32,
    reentry_min: f32,
    reentry_max: f32,
    occluded_ranges: &[Range<Pixels>],
) {
    let target_center = target_origin + target_extent / 2.0;
    let half_extent = current_extent / 2.0;
    let current_min = target_center - spring.position - half_extent;
    let current_max = current_min + current_extent;

    let (outer_min, outer_max) = origin_bounds(
        target_origin,
        target_extent,
        current_extent,
        visible_min,
        visible_max,
    );

    let visible_cursor_min = current_min.max(visible_min);
    let visible_cursor_max = current_max.min(visible_max);
    let completely_outside_viewport = visible_cursor_min >= visible_cursor_max - GEOMETRY_EPSILON;
    let covered_by_occluded_range = !completely_outside_viewport
        && occluded_ranges.iter().any(|range| {
            let start = f32::from(range.start);
            let end = f32::from(range.end);
            start.is_finite()
                && end.is_finite()
                && start < end
                && visible_cursor_min >= start - GEOMETRY_EPSILON
                && visible_cursor_max <= end + GEOMETRY_EPSILON
        });
    let fully_hidden = completely_outside_viewport || covered_by_occluded_range;

    let clamped_min = if fully_hidden {
        let (reentry_min_origin, reentry_max_origin) = origin_bounds(
            target_origin,
            target_extent,
            current_extent,
            reentry_min,
            reentry_max,
        );
        if current_min < outer_min {
            reentry_min_origin.clamp(outer_min, outer_max)
        } else if current_min > outer_max {
            reentry_max_origin.clamp(outer_min, outer_max)
        } else if spring.position > 0.0 {
            reentry_min_origin
                .clamp(outer_min, outer_max)
                .max(current_min)
        } else if spring.position < 0.0 {
            reentry_max_origin
                .clamp(outer_min, outer_max)
                .min(current_min)
        } else {
            current_min
        }
    } else {
        current_min.clamp(outer_min, outer_max)
    };

    if clamped_min != current_min {
        spring.position = target_center - (clamped_min + half_extent);
        spring.velocity = 0.0;
    }
}

#[derive(Clone)]
enum GeometryAnimation {
    Trail([Corner; 4]),
    Rectangle(RectangleAnimation),
}

impl GeometryAnimation {
    fn new_trail() -> Self {
        const RELATIVE_POSITIONS: [AnimationPoint; 4] = [
            AnimationPoint { x: -0.5, y: -0.5 },
            AnimationPoint { x: 0.5, y: -0.5 },
            AnimationPoint { x: 0.5, y: 0.5 },
            AnimationPoint { x: -0.5, y: 0.5 },
        ];

        Self::Trail(RELATIVE_POSITIONS.map(Corner::new))
    }

    fn is_trail(&self) -> bool {
        matches!(self, Self::Trail(_))
    }

    fn snap_to(geometry: CursorGeometry, trail: bool) -> Self {
        if trail {
            let mut animation = Self::new_trail();
            animation.snap(geometry);
            animation
        } else {
            Self::Rectangle(RectangleAnimation::default())
        }
    }

    fn snap(&mut self, geometry: CursorGeometry) {
        match self {
            Self::Trail(corners) => {
                for corner in corners {
                    corner.snap(geometry);
                }
            }
            Self::Rectangle(rectangle) => rectangle.reset(),
        }
    }

    fn translate(&mut self, delta: AnimationPoint) {
        if let Self::Trail(corners) = self {
            for corner in corners {
                corner.current_position = corner.current_position + delta;
                corner.target_position = corner.target_position + delta;
            }
        }
    }

    fn retarget(
        &mut self,
        previous_geometry: CursorGeometry,
        geometry: CursorGeometry,
        viewport: CursorViewport,
        inline_header_ranges: &[Range<Pixels>],
    ) {
        match self {
            Self::Trail(corners) => {
                let mut aligned_corners: [(usize, f32); 4] = std::array::from_fn(|index| {
                    (index, corners[index].direction_alignment(geometry))
                });
                aligned_corners.sort_by(|left, right| left.1.total_cmp(&right.1));
                let mut ranks = [0; 4];
                for (rank, (index, _)) in aligned_corners.into_iter().enumerate() {
                    ranks[index] = rank;
                }
                for (index, corner) in corners.iter_mut().enumerate() {
                    corner.retarget(geometry, ranks[index]);
                }
            }
            Self::Rectangle(rectangle) => {
                rectangle.retarget(previous_geometry, geometry, viewport, inline_header_ranges)
            }
        }
    }

    fn constrain_to_viewport(
        &mut self,
        viewport: CursorViewport,
        target_geometry: CursorGeometry,
        inline_header_ranges: &[Range<Pixels>],
    ) {
        if let Self::Rectangle(rectangle) = self {
            rectangle.constrain_to_viewport(viewport, target_geometry, inline_header_ranges);
        }
    }

    fn update(
        &mut self,
        elapsed_seconds: f32,
        viewport: CursorViewport,
        target_geometry: CursorGeometry,
        inline_header_ranges: &[Range<Pixels>],
    ) -> bool {
        match self {
            Self::Trail(corners) => {
                let max_trail_distance =
                    target_geometry.width.max(target_geometry.height) * MAX_TRAIL_DISTANCE_FACTOR;
                corners.iter_mut().fold(false, |active, corner| {
                    corner.update(elapsed_seconds, max_trail_distance) || active
                })
            }
            Self::Rectangle(rectangle) => rectangle.update(
                elapsed_seconds,
                viewport,
                target_geometry,
                inline_header_ranges,
            ),
        }
    }
}

#[derive(Clone)]
pub(crate) struct CursorAnimationState {
    geometry_animation: GeometryAnimation,
    target_geometry: Option<CursorGeometry>,
    last_logical_position: Option<LogicalCursorPosition>,
    last_viewport: Option<CursorViewport>,
    last_frame_at: Option<Instant>,
    active: bool,
    constrain_inline_headers: bool,
}

#[derive(Default)]
pub(crate) struct CursorAnimationStates {
    states: HashMap<usize, CursorAnimationState>,
    newest_selection_id: Option<usize>,
    newest_state: Option<CursorAnimationState>,
}

impl CursorAnimationStates {
    pub(crate) fn reconcile_newest_selection(&mut self, newest_selection_id: Option<usize>) {
        // Mouse selection begins with a fresh pending selection id. Seed that id from an
        // independent snapshot of the previous newest cursor's geometry and velocity. The
        // snapshot survives selection replacement and visibility filtering, so click animation
        // does not depend on whether a render-time SelectionLayout happens to compare equal to
        // the pending selection.
        if let Some(newest_selection_id) = newest_selection_id
            && self.newest_selection_id != Some(newest_selection_id)
            && !self.states.contains_key(&newest_selection_id)
        {
            let inherited_state = self
                .newest_selection_id
                .and_then(|selection_id| self.states.get(&selection_id).cloned())
                .or_else(|| self.newest_state.clone());
            if let Some(state) = inherited_state {
                self.states.insert(newest_selection_id, state);
            }
        }

        self.newest_selection_id = newest_selection_id;
    }

    pub(crate) fn capture_newest_state(&mut self) {
        if let Some(newest_selection_id) = self.newest_selection_id
            && let Some(state) = self.states.get(&newest_selection_id)
        {
            self.newest_state = Some(state.clone());
        }
    }

    pub(crate) fn update(
        &mut self,
        selection_id: usize,
        logical_position: LogicalCursorPosition,
        target_bounds: Bounds<Pixels>,
        viewport: CursorViewport,
        inline_header_ranges: &[Range<Pixels>],
        trail: bool,
        now: Instant,
    ) -> Option<AnimatedCursor> {
        let state = self.states.entry(selection_id).or_default();
        state.update(
            logical_position,
            target_bounds,
            viewport,
            inline_header_ranges,
            trail,
            now,
        )
    }

    pub(crate) fn remove(&mut self, selection_id: usize) {
        self.states.remove(&selection_id);
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(usize) -> bool) {
        self.states.retain(|selection_id, _| keep(*selection_id));
    }

    pub(crate) fn clear(&mut self) {
        self.states.clear();
        self.newest_selection_id = None;
        self.newest_state = None;
    }

    #[cfg(test)]
    pub(crate) fn has_active_animation(&self) -> bool {
        self.states.values().any(|state| state.active)
    }

    #[cfg(test)]
    pub(crate) fn newest_active_bounds(&self) -> Option<Bounds<Pixels>> {
        let selection_id = self.newest_selection_id?;
        match self.states.get(&selection_id)?.animated_cursor()? {
            AnimatedCursor::Trail(corners) => Some(animated_corners_bounds(&corners)),
            AnimatedCursor::Rectangle(bounds) => Some(bounds),
        }
    }

    #[cfg(test)]
    pub(crate) fn rewind_last_frame_at(&mut self, duration: Duration) {
        for state in self.states.values_mut() {
            if let Some(last_frame_at) = &mut state.last_frame_at {
                *last_frame_at = last_frame_at
                    .checked_sub(duration)
                    .unwrap_or(*last_frame_at);
            }
        }
        if let Some(state) = &mut self.newest_state
            && let Some(last_frame_at) = &mut state.last_frame_at
        {
            *last_frame_at = last_frame_at
                .checked_sub(duration)
                .unwrap_or(*last_frame_at);
        }
    }
}

impl Default for CursorAnimationState {
    fn default() -> Self {
        Self {
            geometry_animation: GeometryAnimation::new_trail(),
            target_geometry: None,
            last_logical_position: None,
            last_viewport: None,
            last_frame_at: None,
            active: false,
            constrain_inline_headers: false,
        }
    }
}

impl CursorAnimationState {
    pub(crate) fn update(
        &mut self,
        logical_position: LogicalCursorPosition,
        target_bounds: Bounds<Pixels>,
        viewport: CursorViewport,
        inline_header_ranges: &[Range<Pixels>],
        trail: bool,
        now: Instant,
    ) -> Option<AnimatedCursor> {
        let target_geometry = CursorGeometry::from_bounds(target_bounds);
        if !target_geometry.is_finite() || !viewport.is_finite() {
            self.reset();
            return None;
        }

        let Some(mut previous_geometry) = self.target_geometry else {
            self.snap(logical_position, target_geometry, viewport, trail, now);
            return None;
        };
        let Some(previous_viewport) = self.last_viewport else {
            self.snap(logical_position, target_geometry, viewport, trail, now);
            return None;
        };

        if self.active && self.geometry_animation.is_trail() != trail {
            self.snap(logical_position, target_geometry, viewport, trail, now);
            return None;
        }

        let logical_position_changed = self.last_logical_position != Some(logical_position);
        let viewport_changed = previous_viewport != viewport;
        let vertically_scrolled =
            previous_viewport.scroll_pixel_position.y != viewport.scroll_pixel_position.y;

        if viewport_changed {
            if !previous_viewport.has_same_layout(viewport) {
                self.snap(logical_position, target_geometry, viewport, trail, now);
                return None;
            }

            self.translate(AnimationPoint {
                x: (previous_viewport.scroll_pixel_position.x - viewport.scroll_pixel_position.x)
                    as f32,
                y: (previous_viewport.scroll_pixel_position.y - viewport.scroll_pixel_position.y)
                    as f32,
            });
            if let Some(target_geometry) = self.target_geometry {
                previous_geometry = target_geometry;
            }
        }

        let target_origin_changed = !previous_geometry.has_same_origin(target_geometry);
        let geometry_size_changed = !previous_geometry.has_same_size(target_geometry);
        let geometry_changed = target_origin_changed || geometry_size_changed;

        if !logical_position_changed && geometry_changed {
            self.snap(logical_position, target_geometry, viewport, trail, now);
            return None;
        }

        self.last_logical_position = Some(logical_position);
        self.last_viewport = Some(viewport);
        self.target_geometry = Some(target_geometry);

        if logical_position_changed && geometry_changed {
            let vertical_target_changed =
                !nearly_equal(previous_geometry.origin.y, target_geometry.origin.y)
                    || !nearly_equal(previous_geometry.height, target_geometry.height);
            self.constrain_inline_headers = vertically_scrolled
                || (self.active && self.constrain_inline_headers && !vertical_target_changed);
            let retarget_header_ranges = if self.constrain_inline_headers || !self.active {
                inline_header_ranges
            } else {
                &[]
            };
            let elapsed = if self.active {
                self.elapsed_since_last_frame(now)
            } else {
                Duration::ZERO
            };
            self.retarget(
                previous_geometry,
                target_geometry,
                viewport,
                retarget_header_ranges,
                trail,
            );
            let post_advance_header_ranges = if self.constrain_inline_headers {
                inline_header_ranges
            } else {
                &[]
            };
            self.advance(elapsed, viewport, post_advance_header_ranges);
            self.last_frame_at = Some(now);
        } else if self.active {
            if vertically_scrolled {
                self.constrain_inline_headers = true;
            }
            let active_header_ranges = if self.constrain_inline_headers {
                inline_header_ranges
            } else {
                &[]
            };
            if viewport_changed {
                self.geometry_animation.constrain_to_viewport(
                    viewport,
                    target_geometry,
                    active_header_ranges,
                );
            }
            let elapsed = self.elapsed_since_last_frame(now);
            self.advance(elapsed, viewport, active_header_ranges);
            self.last_frame_at = Some(now);
        }

        self.animated_cursor()
    }

    fn animated_cursor(&self) -> Option<AnimatedCursor> {
        self.active
            .then(|| match (&self.geometry_animation, self.target_geometry) {
                (GeometryAnimation::Trail(corners), _) => {
                    AnimatedCursor::Trail(corners.map(|corner| {
                        point(px(corner.current_position.x), px(corner.current_position.y))
                    }))
                }
                (GeometryAnimation::Rectangle(rectangle), Some(target)) => {
                    AnimatedCursor::Rectangle(rectangle.current_geometry(target).to_bounds())
                }
                (GeometryAnimation::Rectangle(_), None) => {
                    AnimatedCursor::Rectangle(Bounds::default())
                }
            })
    }

    fn translate(&mut self, delta: AnimationPoint) {
        self.geometry_animation.translate(delta);
        if let Some(target_geometry) = &mut self.target_geometry {
            target_geometry.origin = target_geometry.origin + delta;
        }
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    fn snap(
        &mut self,
        logical_position: LogicalCursorPosition,
        geometry: CursorGeometry,
        viewport: CursorViewport,
        trail: bool,
        now: Instant,
    ) {
        self.geometry_animation = GeometryAnimation::snap_to(geometry, trail);
        self.target_geometry = Some(geometry);
        self.last_logical_position = Some(logical_position);
        self.last_viewport = Some(viewport);
        self.last_frame_at = Some(now);
        self.active = false;
        self.constrain_inline_headers = false;
    }

    fn retarget(
        &mut self,
        previous_geometry: CursorGeometry,
        geometry: CursorGeometry,
        viewport: CursorViewport,
        inline_header_ranges: &[Range<Pixels>],
        trail: bool,
    ) {
        if self.geometry_animation.is_trail() != trail {
            self.geometry_animation = GeometryAnimation::snap_to(previous_geometry, trail);
        }
        self.geometry_animation.retarget(
            previous_geometry,
            geometry,
            viewport,
            inline_header_ranges,
        );
    }

    fn elapsed_since_last_frame(&self, now: Instant) -> Duration {
        self.last_frame_at
            .and_then(|last_frame_at| now.checked_duration_since(last_frame_at))
            .unwrap_or_default()
            .min(MAX_FRAME_DURATION)
    }

    fn advance(
        &mut self,
        elapsed: Duration,
        viewport: CursorViewport,
        inline_header_ranges: &[Range<Pixels>],
    ) {
        let Some(target_geometry) = self.target_geometry else {
            self.active = false;
            self.constrain_inline_headers = false;
            return;
        };
        self.active = self.geometry_animation.update(
            elapsed.as_secs_f32(),
            viewport,
            target_geometry,
            inline_header_ranges,
        );
        if !self.active {
            self.geometry_animation.snap(target_geometry);
            self.constrain_inline_headers = false;
        }
    }
}

fn base_animation_length(horizontal_jump: f32, vertical_jump: f32) -> f32 {
    let is_short_jump = horizontal_jump.abs() <= SHORT_MOVE_THRESHOLD
        && vertical_jump.abs() <= SPRING_RESET_EPSILON;
    if is_short_jump {
        ANIMATION_LENGTH_SECONDS.min(SHORT_ANIMATION_LENGTH_SECONDS)
    } else {
        ANIMATION_LENGTH_SECONDS
    }
}

fn nearly_equal(left: f32, right: f32) -> bool {
    (left - right).abs() <= GEOMETRY_EPSILON
}

fn animated_corners_bounds(corners: &[Point<Pixels>; 4]) -> Bounds<Pixels> {
    let min_x = corners
        .iter()
        .map(|point| point.x)
        .min()
        .expect("the corners argument is a 4 item array, which should always have an x min");
    let max_x = corners
        .iter()
        .map(|point| point.x)
        .max()
        .expect("the corners argument is a 4 item array, which should always have an x max");
    let min_y = corners
        .iter()
        .map(|point| point.y)
        .min()
        .expect("the corners argument is a 4 item array, which should always have a y min");
    let max_y = corners
        .iter()
        .map(|point| point.y)
        .max()
        .expect("the corners argument is a 4 item array, which should always have a y max");
    Bounds::from_corners(point(min_x, min_y), point(max_x, max_y))
}

pub(crate) fn animated_corners_overlap_target(
    target_bounds: Bounds<Pixels>,
    corners: &[Point<Pixels>; 4],
) -> bool {
    animated_corners_bounds(corners).intersects(&target_bounds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::size;

    impl CursorGeometry {
        fn corners(self) -> [AnimationPoint; 4] {
            [
                self.origin,
                AnimationPoint {
                    x: self.origin.x + self.width,
                    y: self.origin.y,
                },
                AnimationPoint {
                    x: self.origin.x + self.width,
                    y: self.origin.y + self.height,
                },
                AnimationPoint {
                    x: self.origin.x,
                    y: self.origin.y + self.height,
                },
            ]
        }
    }

    impl CursorAnimationState {
        fn current_positions(&self) -> [AnimationPoint; 4] {
            match &self.geometry_animation {
                GeometryAnimation::Trail(corners) => corners.map(|corner| corner.current_position),
                GeometryAnimation::Rectangle(rectangle) => self
                    .target_geometry
                    .map(|target| rectangle.current_geometry(target).corners())
                    .unwrap_or_default(),
            }
        }

        fn trail_corners(&self) -> &[Corner; 4] {
            match &self.geometry_animation {
                GeometryAnimation::Trail(corners) => corners,
                GeometryAnimation::Rectangle(_) => panic!("expected trail animation state"),
            }
        }

        fn rectangle_animation(&self) -> &RectangleAnimation {
            match &self.geometry_animation {
                GeometryAnimation::Rectangle(rectangle) => rectangle,
                GeometryAnimation::Trail(_) => panic!("expected rectangle animation state"),
            }
        }
    }

    fn bounds(x: f32, y: f32) -> Bounds<Pixels> {
        bounds_with_width(x, y, 2.0)
    }

    fn bounds_with_width(x: f32, y: f32, width: f32) -> Bounds<Pixels> {
        Bounds {
            origin: point(px(x), px(y)),
            size: size(px(width), px(20.0)),
        }
    }

    fn viewport(scroll_y: f64) -> CursorViewport {
        let text_bounds = Bounds {
            origin: point(px(0.0), px(0.0)),
            size: size(px(800.0), px(600.0)),
        };
        CursorViewport::new(
            point(px(0.0), px(0.0)),
            text_bounds,
            Edges::default(),
            text_bounds,
            point(0.0, scroll_y),
            point(0.0, scroll_y * 20.0),
            px(20.0),
            px(8.0),
        )
    }

    fn logical_position(row: u32, column: u32) -> LogicalCursorPosition {
        LogicalCursorPosition { row, column }
    }

    fn assert_converges_to(
        state: &mut CursorAnimationState,
        logical_position: LogicalCursorPosition,
        target_bounds: Bounds<Pixels>,
        viewport: CursorViewport,
        trail: bool,
        now: Instant,
    ) {
        for frame in 1..30 {
            state.update(
                logical_position,
                target_bounds,
                viewport,
                &[],
                trail,
                now + Duration::from_millis(frame * 16),
            );
        }

        assert!(!state.active);
        let target_geometry = CursorGeometry::from_bounds(target_bounds);
        assert_eq!(state.current_positions(), target_geometry.corners());
    }

    fn animated_cursor_bounds(cursor: AnimatedCursor, trail: bool) -> Bounds<Pixels> {
        match (cursor, trail) {
            (AnimatedCursor::Trail(corners), true) => animated_corners_bounds(&corners),
            (AnimatedCursor::Rectangle(bounds), false) => bounds,
            (other, expected_trail) => {
                panic!("expected trail={expected_trail}, got {other:?}")
            }
        }
    }

    fn expect_trail_corners(cursor: Option<AnimatedCursor>) -> [Point<Pixels>; 4] {
        match cursor {
            Some(AnimatedCursor::Trail(corners)) => corners,
            other => panic!("expected trail cursor, got {other:?}"),
        }
    }

    fn assert_rect_size(rect: Bounds<Pixels>, expected_width: f32, expected_height: f32) {
        let width = f32::from(rect.size.width);
        let height = f32::from(rect.size.height);
        assert!(
            (width - expected_width).abs() <= GEOMETRY_EPSILON,
            "expected width {expected_width}, got {width}"
        );
        assert!(
            (height - expected_height).abs() <= GEOMETRY_EPSILON,
            "expected height {expected_height}, got {height}"
        );
    }

    fn assert_in_vertical_bounds(bounds: Bounds<Pixels>, min_y: f32, max_y: f32, context: &str) {
        assert!(
            f32::from(bounds.top()) >= min_y - GEOMETRY_EPSILON
                && f32::from(bounds.bottom()) <= max_y + GEOMETRY_EPSILON,
            "cursor left vertical bounds [{min_y}, {max_y}] ({context}): {bounds:?}"
        );
    }

    fn assert_in_horizontal_bounds(bounds: Bounds<Pixels>, min_x: f32, max_x: f32, context: &str) {
        assert!(
            f32::from(bounds.left()) >= min_x - GEOMETRY_EPSILON
                && f32::from(bounds.right()) <= max_x + GEOMETRY_EPSILON,
            "cursor left horizontal bounds [{min_x}, {max_x}] ({context}): {bounds:?}"
        );
    }

    fn sticky_viewport(scroll_y: f64, sticky_header_height: f32) -> CursorViewport {
        let text_bounds = Bounds {
            origin: point(px(0.0), px(0.0)),
            size: size(px(800.0), px(200.0)),
        };
        CursorViewport::new(
            point(px(0.0), px(0.0)),
            text_bounds,
            Edges {
                top: px(sticky_header_height),
                ..Default::default()
            },
            text_bounds,
            point(0.0, scroll_y),
            point(0.0, scroll_y * 20.0),
            px(20.0),
            px(8.0),
        )
    }

    fn horizontal_scroll_viewport(
        content_origin_x: f32,
        scroll_px_x: f64,
        cell_width: f32,
    ) -> CursorViewport {
        let text_bounds = Bounds {
            origin: point(px(0.0), px(0.0)),
            size: size(px(800.0), px(600.0)),
        };
        CursorViewport::new(
            point(px(content_origin_x), px(0.0)),
            text_bounds,
            Edges::default(),
            text_bounds,
            point(scroll_px_x / f64::from(cell_width), 0.0),
            point(scroll_px_x, 0.0),
            px(20.0),
            px(cell_width),
        )
    }

    #[derive(Clone)]
    struct TestAnimation {
        state: CursorAnimationState,
        viewport: CursorViewport,
        trail: bool,
        now: Instant,
        position: LogicalCursorPosition,
        target: Bounds<Pixels>,
    }

    impl TestAnimation {
        fn new(
            trail: bool,
            viewport: CursorViewport,
            position: LogicalCursorPosition,
            target: Bounds<Pixels>,
        ) -> Self {
            let now = Instant::now();
            let mut state = CursorAnimationState::default();
            state.update(position, target, viewport, &[], trail, now);
            Self {
                state,
                viewport,
                trail,
                now,
                position,
                target,
            }
        }

        fn disabled_trail(position: LogicalCursorPosition, target: Bounds<Pixels>) -> Self {
            Self::new(false, viewport(0.0), position, target)
        }

        fn update(
            &mut self,
            elapsed: Duration,
            position: LogicalCursorPosition,
            target: Bounds<Pixels>,
            viewport: CursorViewport,
        ) -> Option<Bounds<Pixels>> {
            self.update_with_inline_headers(elapsed, position, target, viewport, &[])
        }

        fn update_with_inline_headers(
            &mut self,
            elapsed: Duration,
            position: LogicalCursorPosition,
            target: Bounds<Pixels>,
            viewport: CursorViewport,
            inline_header_ranges: &[Range<Pixels>],
        ) -> Option<Bounds<Pixels>> {
            self.now += elapsed;
            self.position = position;
            self.target = target;
            self.viewport = viewport;
            self.state
                .update(
                    position,
                    target,
                    viewport,
                    inline_header_ranges,
                    self.trail,
                    self.now,
                )
                .map(|cursor| animated_cursor_bounds(cursor, self.trail))
        }

        fn move_to(
            &mut self,
            position: LogicalCursorPosition,
            target: Bounds<Pixels>,
        ) -> Option<Bounds<Pixels>> {
            self.update(Duration::ZERO, position, target, self.viewport)
        }

        fn advance(&mut self, elapsed: Duration) -> Option<Bounds<Pixels>> {
            self.update(elapsed, self.position, self.target, self.viewport)
        }

        fn advance_frames(&mut self, count: usize) -> Option<Bounds<Pixels>> {
            let mut last = None;
            for _ in 0..count {
                last = self.advance(Duration::from_millis(16));
            }
            last
        }

        fn drive_to_completion(
            &mut self,
            mut check_frame: impl FnMut(usize, Bounds<Pixels>),
        ) -> usize {
            let mut frames = 0;
            for frame in 1..30 {
                let Some(rect) = self.advance(Duration::from_millis(16)) else {
                    break;
                };
                check_frame(frame, rect);
                frames += 1;
            }
            assert!(!self.state.active);
            let actual = self.state.current_positions();
            let expected = CursorGeometry::from_bounds(self.target).corners();
            for (actual_corner, expected_corner) in actual.into_iter().zip(expected) {
                assert!(
                    (actual_corner.x - expected_corner.x).abs() <= GEOMETRY_EPSILON
                        && (actual_corner.y - expected_corner.y).abs() <= GEOMETRY_EPSILON,
                    "expected final corner {expected_corner:?}, got {actual_corner:?}"
                );
            }
            frames
        }
    }

    fn assert_repeated_paging_stays_in_vertical_bounds(
        initial_position: LogicalCursorPosition,
        initial_bounds: Bounds<Pixels>,
        initial_viewport: CursorViewport,
        min_y: f32,
        max_y: f32,
        step_state: impl Fn(u32) -> (LogicalCursorPosition, Bounds<Pixels>, CursorViewport),
    ) {
        let mut animation =
            TestAnimation::new(false, initial_viewport, initial_position, initial_bounds);

        for step in 1..=20 {
            let (position, target, current_viewport) = step_state(step);
            for (frame_index, elapsed_ms) in
                [if step == 1 { 0 } else { 16 }, 16].into_iter().enumerate()
            {
                let rect = animation
                    .update(
                        Duration::from_millis(elapsed_ms),
                        position,
                        target,
                        current_viewport,
                    )
                    .expect("paging should animate");
                assert_rect_size(rect, 2.0, 20.0);
                assert_in_vertical_bounds(
                    rect,
                    min_y,
                    max_y,
                    &format!("step {step} (+{}ms)", frame_index * 16),
                );
            }
        }

        animation.drive_to_completion(|_, _| {});
    }

    const HORIZONTAL_REVERSAL_CELL_WIDTH: f32 = 8.5;

    fn horizontal_reversal_block(
        content_origin_x: f32,
        row: u32,
        column: u32,
        scroll_px_x: f64,
    ) -> Bounds<Pixels> {
        bounds_with_width(
            content_origin_x + column as f32 * HORIZONTAL_REVERSAL_CELL_WIDTH - scroll_px_x as f32,
            row as f32 * 20.0,
            HORIZONTAL_REVERSAL_CELL_WIDTH,
        )
    }

    fn start_horizontal_reversal_near_left_edge(
        content_origin_x: f32,
        target_row: u32,
    ) -> TestAnimation {
        let initial_viewport =
            horizontal_scroll_viewport(content_origin_x, 0.0, HORIZONTAL_REVERSAL_CELL_WIDTH);
        let block =
            |row: u32, column: u32| horizontal_reversal_block(content_origin_x, row, column, 0.0);

        let mut animation = TestAnimation::new(
            false,
            initial_viewport,
            logical_position(0, 14),
            block(0, 14),
        );
        if target_row != 0 {
            animation.move_to(logical_position(target_row, 14), block(target_row, 14));
        }
        animation.move_to(logical_position(target_row, 7), block(target_row, 7));
        animation.update(
            Duration::from_millis(16),
            logical_position(target_row, 0),
            block(target_row, 0),
            initial_viewport,
        );
        animation.update(
            Duration::from_millis(2),
            logical_position(target_row, 8),
            block(target_row, 8),
            initial_viewport,
        );
        animation
    }

    #[test]
    fn spring_converges() {
        let mut spring = DampedSpringAnimation {
            position: 100.0,
            velocity: 0.0,
        };

        for _ in 0..60 {
            spring.update(1.0 / 120.0, 0.1);
        }

        assert_eq!(spring.position, 0.0);
        assert_eq!(spring.velocity, 0.0);
    }

    #[test]
    fn first_position_snaps_and_reset_forgets_it() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        assert!(
            state
                .update(
                    logical_position(1, 1),
                    bounds(10.0, 20.0),
                    viewport(0.0),
                    &[],
                    true,
                    now,
                )
                .is_none()
        );
        assert!(!state.active);
        assert_eq!(state.current_positions()[0].x, 10.0);

        state.reset();
        assert!(state.target_geometry.is_none());
        assert!(state.last_logical_position.is_none());
    }

    #[test]
    fn mid_flight_retarget_starts_from_current_geometry() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now,
        );
        state.update(
            logical_position(0, 10),
            bounds(100.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now,
        );
        state.update(
            logical_position(0, 10),
            bounds(100.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now + Duration::from_millis(16),
        );
        let position_before_retarget = state.current_positions();

        state.update(
            logical_position(0, 20),
            bounds(200.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now + Duration::from_millis(16),
        );
        assert_eq!(state.current_positions(), position_before_retarget);

        for frame in 2..30 {
            state.update(
                logical_position(0, 20),
                bounds(200.0, 0.0),
                viewport(0.0),
                &[],
                true,
                now + Duration::from_millis(frame * 16),
            );
        }
        assert!(!state.active);
        assert_eq!(state.current_positions()[0].x, 200.0);
    }

    #[test]
    fn short_horizontal_movement_uses_short_duration() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now,
        );
        state.update(
            logical_position(0, 1),
            bounds(4.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now,
        );

        let corners = state.trail_corners();
        assert!((corners[0].animation_length - 0.05).abs() < f32::EPSILON);
        assert!((corners[3].animation_length - 0.045).abs() < f32::EPSILON);
        assert!((corners[1].animation_length - 0.02).abs() < f32::EPSILON);
        assert!((corners[2].animation_length - 0.02).abs() < f32::EPSILON);
    }

    #[test]
    fn short_mid_flight_retarget_preserves_momentum() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now,
        );
        state.update(
            logical_position(0, 1),
            bounds(4.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now,
        );
        state.update(
            logical_position(0, 1),
            bounds(4.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now + Duration::from_millis(16),
        );
        let velocity_before_retarget = state.trail_corners()[0].horizontal_animation.velocity;
        assert_ne!(velocity_before_retarget, 0.0);

        state.update(
            logical_position(0, 2),
            bounds(8.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now + Duration::from_millis(16),
        );

        assert_eq!(
            state.trail_corners()[0].horizontal_animation.velocity,
            velocity_before_retarget
        );
    }

    #[test]
    fn movement_after_idle_starts_from_previous_geometry() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now,
        );

        let corners = expect_trail_corners(state.update(
            logical_position(0, 1),
            bounds(4.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now + Duration::from_secs(5),
        ));
        assert_eq!(corners[0].x, px(0.0));

        let corners = expect_trail_corners(state.update(
            logical_position(0, 1),
            bounds(4.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now + Duration::from_secs(5) + Duration::from_millis(16),
        ));
        assert!(corners[0].x > px(0.0));
        assert!(corners[0].x < px(4.0));
    }

    #[test]
    fn moving_to_a_wider_cursor_animates_and_converges() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update(
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 8.0),
            viewport(0.0),
            &[],
            true,
            now,
        );

        assert!(
            state
                .update(
                    logical_position(0, 1),
                    bounds_with_width(8.0, 0.0, 16.0),
                    viewport(0.0),
                    &[],
                    true,
                    now,
                )
                .is_some()
        );
        assert!(state.active);

        assert_converges_to(
            &mut state,
            logical_position(0, 1),
            bounds_with_width(8.0, 0.0, 16.0),
            viewport(0.0),
            true,
            now,
        );
    }

    #[test]
    fn moving_to_a_narrower_cursor_animates_and_converges() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update(
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 16.0),
            viewport(0.0),
            &[],
            true,
            now,
        );

        assert!(
            state
                .update(
                    logical_position(0, 1),
                    bounds_with_width(16.0, 0.0, 8.0),
                    viewport(0.0),
                    &[],
                    true,
                    now,
                )
                .is_some()
        );
        assert!(state.active);

        assert_converges_to(
            &mut state,
            logical_position(0, 1),
            bounds_with_width(16.0, 0.0, 8.0),
            viewport(0.0),
            true,
            now,
        );
    }

    #[test]
    fn one_cell_movement_overlaps_target_only_after_advancing() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let target = bounds_with_width(8.0, 0.0, 8.0);
        state.update(
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 8.0),
            viewport(0.0),
            &[],
            true,
            now,
        );

        let corners = expect_trail_corners(state.update(
            logical_position(0, 1),
            target,
            viewport(0.0),
            &[],
            true,
            now,
        ));
        assert!(!animated_corners_overlap_target(target, &corners));

        let corners = expect_trail_corners(state.update(
            logical_position(0, 1),
            target,
            viewport(0.0),
            &[],
            true,
            now + Duration::from_millis(16),
        ));
        assert!(animated_corners_overlap_target(target, &corners));

        let mut vertical_state = CursorAnimationState::default();
        let vertical_target = bounds_with_width(0.0, 20.0, 8.0);
        vertical_state.update(
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 8.0),
            viewport(0.0),
            &[],
            true,
            now,
        );
        let corners = expect_trail_corners(vertical_state.update(
            logical_position(1, 0),
            vertical_target,
            viewport(0.0),
            &[],
            true,
            now,
        ));
        assert!(!animated_corners_overlap_target(vertical_target, &corners));

        let corners = expect_trail_corners(vertical_state.update(
            logical_position(1, 0),
            vertical_target,
            viewport(0.0),
            &[],
            true,
            now + Duration::from_millis(16),
        ));
        assert!(animated_corners_overlap_target(vertical_target, &corners));
    }

    #[test]
    fn geometry_change_without_logical_movement_snaps() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update(
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 8.0),
            viewport(0.0),
            &[],
            true,
            now,
        );

        assert!(
            state
                .update(
                    logical_position(0, 0),
                    bounds_with_width(4.0, 0.0, 16.0),
                    viewport(0.0),
                    &[],
                    true,
                    now + Duration::from_millis(16),
                )
                .is_none()
        );
        assert!(!state.active);
        assert_eq!(state.current_positions()[0].x, 4.0);
        assert_eq!(state.current_positions()[1].x, 20.0);
    }

    #[test]
    fn long_movement_ranks_leading_corners_ahead_of_trailing_corners() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now,
        );
        state.update(
            logical_position(0, 20),
            bounds(100.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now,
        );

        let corners = state.trail_corners();
        assert!(corners[1].animation_length < corners[0].animation_length);
        assert!(corners[2].animation_length < corners[3].animation_length);
    }

    #[test]
    fn diagonal_bar_jump_keeps_dimensionally_leading_edge_together() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now,
        );
        state.update(
            logical_position(10, 25),
            bounds(200.0, 200.0),
            viewport(0.0),
            &[],
            true,
            now,
        );

        // Match the reference implementation: hard-snap alignment uses a jump vector
        // normalized independently by cursor width and height. For a 2x20 bar moving 200px on
        // both axes, horizontal travel dominates in cursor dimensions, so both right corners
        // form one leading edge instead of only the diagonal-most corner racing ahead.
        let corners = state.trail_corners();
        assert!((corners[1].animation_length - SNAP_ANIMATION_LENGTH_SECONDS).abs() < f32::EPSILON);
        assert!((corners[2].animation_length - SNAP_ANIMATION_LENGTH_SECONDS).abs() < f32::EPSILON);
        assert!(corners[0].animation_length > SNAP_ANIMATION_LENGTH_SECONDS);
        assert!(corners[3].animation_length > SNAP_ANIMATION_LENGTH_SECONDS);

        state.update(
            logical_position(10, 25),
            bounds(200.0, 200.0),
            viewport(0.0),
            &[],
            true,
            now + Duration::from_millis(16),
        );
        let positions = state.current_positions();
        let leading_edge_height = positions[2].y - positions[1].y;
        assert!((leading_edge_height - 20.0).abs() < GEOMETRY_EPSILON);
    }

    #[test]
    fn moving_down_while_the_viewport_scrolls_starts_animation() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now,
        );

        assert!(
            state
                .update(
                    logical_position(1, 0),
                    bounds(0.0, 0.0),
                    viewport(1.0),
                    &[],
                    true,
                    now,
                )
                .is_some()
        );
        assert!(state.active);
    }

    #[test]
    fn moving_up_while_the_viewport_scrolls_starts_animation() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update(
            logical_position(1, 0),
            bounds(0.0, 0.0),
            viewport(1.0),
            &[],
            true,
            now,
        );

        assert!(
            state
                .update(
                    logical_position(0, 0),
                    bounds(0.0, 0.0),
                    viewport(0.0),
                    &[],
                    true,
                    now,
                )
                .is_some()
        );
        assert!(state.active);
    }

    #[test]
    fn scrolling_during_animation_preserves_motion_and_velocity() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now,
        );
        state.update(
            logical_position(0, 10),
            bounds(100.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now,
        );
        state.update(
            logical_position(0, 10),
            bounds(100.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now + Duration::from_millis(16),
        );
        assert!(state.active);
        let positions_before_scroll = state.current_positions();
        let velocities_before_scroll = state.trail_corners().map(|corner| {
            (
                corner.horizontal_animation.velocity,
                corner.vertical_animation.velocity,
            )
        });

        assert!(
            state
                .update(
                    logical_position(0, 10),
                    bounds(100.0, -20.0),
                    viewport(1.0),
                    &[],
                    true,
                    now + Duration::from_millis(16),
                )
                .is_some()
        );
        assert!(state.active);
        assert_eq!(
            state.current_positions(),
            positions_before_scroll.map(|position| AnimationPoint {
                x: position.x,
                y: position.y - 20.0,
            })
        );
        assert_eq!(
            state.trail_corners().map(|corner| (
                corner.horizontal_animation.velocity,
                corner.vertical_animation.velocity,
            )),
            velocities_before_scroll
        );
    }

    #[test]
    fn layout_changes_snap_even_during_animation() {
        let now = Instant::now();

        for changed_viewport in [
            CursorViewport {
                line_height: px(24.0),
                ..viewport(0.0)
            },
            CursorViewport {
                text_bounds: Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(700.0), px(500.0)),
                },
                ..viewport(0.0)
            },
            CursorViewport {
                em_advance: px(10.0),
                ..viewport(0.0)
            },
        ] {
            let mut state = CursorAnimationState::default();
            state.update(
                logical_position(0, 0),
                bounds(0.0, 0.0),
                viewport(0.0),
                &[],
                true,
                now,
            );
            state.update(
                logical_position(0, 10),
                bounds(100.0, 0.0),
                viewport(0.0),
                &[],
                true,
                now,
            );
            assert!(state.active);

            assert!(
                state
                    .update(
                        logical_position(0, 10),
                        bounds(100.0, 0.0),
                        changed_viewport,
                        &[],
                        true,
                        now + Duration::from_millis(16),
                    )
                    .is_none()
            );
            assert!(!state.active);
            assert_eq!(state.current_positions()[0].x, 100.0);
        }
    }

    #[test]
    fn invalid_or_large_elapsed_time_never_produces_non_finite_values() {
        let mut spring = DampedSpringAnimation {
            position: 100.0,
            velocity: 10.0,
        };
        spring.update(f32::NAN, 0.1);
        assert!(spring.position.is_finite());
        assert!(spring.velocity.is_finite());

        spring.position = f32::INFINITY;
        spring.velocity = f32::NEG_INFINITY;
        spring.update(1.0, 0.1);
        assert!(spring.position.is_finite());
        assert!(spring.velocity.is_finite());
    }

    #[test]
    fn multiple_cursor_states_animate_independently_and_cleanup() {
        let now = Instant::now();
        let mut states = CursorAnimationStates::default();

        for (selection_id, x) in [(1, 0.0), (2, 40.0)] {
            assert!(
                states
                    .update(
                        selection_id,
                        logical_position(0, selection_id as u32),
                        bounds(x, 0.0),
                        viewport(0.0),
                        &[],
                        true,
                        now,
                    )
                    .is_none()
            );
            assert!(
                states
                    .update(
                        selection_id,
                        logical_position(0, selection_id as u32 + 1),
                        bounds(x + 4.0, 0.0),
                        viewport(0.0),
                        &[],
                        true,
                        now,
                    )
                    .is_some()
            );
        }

        assert_eq!(states.states.len(), 2);
        let second_cursor_before = states.states.get(&2).unwrap().current_positions();

        states.update(
            1,
            logical_position(0, 3),
            bounds(8.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now + Duration::from_millis(16),
        );

        assert_eq!(
            states.states.get(&2).unwrap().current_positions(),
            second_cursor_before
        );

        states.retain(|selection_id| selection_id == 1);
        assert_eq!(states.states.len(), 1);
        assert!(states.states.contains_key(&1));
        states.clear();
        assert!(states.states.is_empty());
    }

    #[test]
    fn replacing_newest_selection_id_preserves_click_animation() {
        let now = Instant::now();
        let mut states = CursorAnimationStates::default();

        states.reconcile_newest_selection(Some(1));
        assert!(
            states
                .update(
                    1,
                    logical_position(0, 0),
                    bounds(0.0, 0.0),
                    viewport(0.0),
                    &[],
                    true,
                    now,
                )
                .is_none()
        );

        states.capture_newest_state();
        states.reconcile_newest_selection(Some(2));
        assert!(states.states.contains_key(&1));
        assert!(states.states.contains_key(&2));
        states.retain(|selection_id| selection_id == 2);
        assert!(!states.states.contains_key(&1));
        assert!(
            states
                .update(
                    2,
                    logical_position(4, 8),
                    bounds(80.0, 80.0),
                    viewport(0.0),
                    &[],
                    true,
                    now,
                )
                .is_some()
        );
    }

    #[test]
    fn adding_cursor_inherits_previous_newest_geometry_without_removing_it() {
        let now = Instant::now();
        let mut states = CursorAnimationStates::default();

        states.reconcile_newest_selection(Some(1));
        states.update(
            1,
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now,
        );

        states.capture_newest_state();
        states.reconcile_newest_selection(Some(2));
        assert!(states.states.contains_key(&1));
        assert!(states.states.contains_key(&2));
        assert!(
            states
                .update(
                    2,
                    logical_position(4, 8),
                    bounds(80.0, 80.0),
                    viewport(0.0),
                    &[],
                    true,
                    now,
                )
                .is_some()
        );
        assert_eq!(
            states.states.get(&1).unwrap().last_logical_position,
            Some(logical_position(0, 0))
        );
    }

    #[test]
    fn newest_geometry_snapshot_survives_state_visibility_cleanup() {
        let now = Instant::now();
        let mut states = CursorAnimationStates::default();

        states.reconcile_newest_selection(Some(1));
        states.update(
            1,
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            &[],
            true,
            now,
        );
        states.capture_newest_state();
        states.retain(|_| false);
        assert!(states.states.is_empty());

        states.reconcile_newest_selection(Some(2));
        assert!(states.states.contains_key(&2));
        assert!(
            states
                .update(
                    2,
                    logical_position(4, 8),
                    bounds(80.0, 80.0),
                    viewport(0.0),
                    &[],
                    true,
                    now,
                )
                .is_some()
        );
    }

    #[test]
    fn disabled_trail_preserves_cursor_size_during_long_horizontal_jump() {
        let mut animation = TestAnimation::disabled_trail(logical_position(0, 0), bounds(0.0, 0.0));
        let initial = animation
            .move_to(logical_position(0, 25), bounds(200.0, 0.0))
            .unwrap();
        assert_rect_size(initial, 2.0, 20.0);
        assert!(
            (animation.state.rectangle_animation().animation_length - ANIMATION_LENGTH_SECONDS)
                .abs()
                < f32::EPSILON
        );

        let mut previous_x = 0.0;
        let intermediate_frames = animation.drive_to_completion(|_, rect| {
            assert_rect_size(rect, 2.0, 20.0);
            let current_x = f32::from(rect.left());
            assert!(current_x > previous_x && current_x < 200.0);
            previous_x = current_x;
        });
        assert!(intermediate_frames >= 3);
    }

    #[test]
    fn disabled_trail_preserves_cursor_size_during_diagonal_jump() {
        let mut animation = TestAnimation::disabled_trail(logical_position(0, 0), bounds(0.0, 0.0));
        let initial = animation
            .move_to(logical_position(10, 25), bounds(200.0, 200.0))
            .unwrap();
        assert_rect_size(initial, 2.0, 20.0);

        let intermediate_frames = animation.drive_to_completion(|_, rect| {
            assert_rect_size(rect, 2.0, 20.0);
            assert!(f32::from(rect.left()) > 0.0 && f32::from(rect.left()) < 200.0);
            assert!(f32::from(rect.top()) > 0.0 && f32::from(rect.top()) < 200.0);
        });
        assert!(intermediate_frames >= 3);
    }

    #[test]
    fn disabled_trail_short_movement_uses_short_duration_and_preserves_momentum() {
        let mut animation = TestAnimation::disabled_trail(logical_position(0, 0), bounds(0.0, 0.0));
        animation.move_to(logical_position(0, 1), bounds(4.0, 0.0));
        assert!(
            (animation.state.rectangle_animation().animation_length
                - SHORT_ANIMATION_LENGTH_SECONDS)
                .abs()
                < f32::EPSILON
        );

        let rect = animation.advance(Duration::from_millis(16)).unwrap();
        assert_rect_size(rect, 2.0, 20.0);
        let velocity_before_retarget = animation.state.rectangle_animation().horizontal.velocity;
        assert_ne!(velocity_before_retarget, 0.0);

        let rect = animation
            .move_to(logical_position(0, 2), bounds(8.0, 0.0))
            .unwrap();
        assert_rect_size(rect, 2.0, 20.0);
        assert_eq!(
            animation.state.rectangle_animation().horizontal.velocity,
            velocity_before_retarget
        );

        animation.drive_to_completion(|_, _| {});
    }

    #[test]
    fn disabled_trail_width_changes_use_shared_duration_without_inverting() {
        for (target_position, target_bounds, expected_duration) in [
            (
                logical_position(2, 20),
                bounds_with_width(160.0, 40.0, 16.0),
                ANIMATION_LENGTH_SECONDS,
            ),
            (
                logical_position(0, 16),
                bounds_with_width(128.0, 0.0, 16.0),
                ANIMATION_LENGTH_SECONDS,
            ),
            (
                logical_position(0, 2),
                bounds_with_width(16.0, 0.0, 16.0),
                SHORT_ANIMATION_LENGTH_SECONDS,
            ),
        ] {
            let mut animation = TestAnimation::disabled_trail(
                logical_position(0, 0),
                bounds_with_width(0.0, 0.0, 8.0),
            );
            animation.move_to(target_position, target_bounds);
            assert!(
                (animation.state.rectangle_animation().animation_length - expected_duration).abs()
                    < f32::EPSILON,
                "expected duration {expected_duration}, got {}",
                animation.state.rectangle_animation().animation_length
            );

            animation.drive_to_completion(|frame, rect| {
                let width = f32::from(rect.size.width);
                assert!(
                    width >= 8.0 - GEOMETRY_EPSILON && width <= 16.0 + GEOMETRY_EPSILON,
                    "cursor width inverted or stretched on frame {frame}: {width}"
                );
            });
        }
    }

    #[test]
    fn toggling_trail_mid_animation_snaps_to_avoid_skew() {
        let mut animation = TestAnimation::new(
            true,
            viewport(0.0),
            logical_position(0, 0),
            bounds(0.0, 0.0),
        );
        animation.move_to(logical_position(0, 25), bounds(200.0, 0.0));
        let stretched = animation.advance(Duration::from_millis(16)).unwrap();
        assert!(f32::from(stretched.size.width) > 10.0);

        animation.trail = false;
        assert!(animation.advance(Duration::from_millis(16)).is_none());
        assert!(!animation.state.active);
        assert_eq!(animation.state.current_positions()[0].x, 200.0);
        assert_eq!(animation.state.current_positions()[1].x, 202.0);

        animation.update(
            Duration::from_millis(16),
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
        );
        let rigid = animation.advance(Duration::from_millis(16)).unwrap();
        assert_rect_size(rigid, 2.0, 20.0);
    }

    #[test]
    fn disabled_trail_repeated_page_down_keeps_cursor_in_viewport() {
        assert_repeated_paging_stays_in_vertical_bounds(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            0.0,
            600.0,
            |step| {
                let row = step * 30;
                (
                    logical_position(row, 0),
                    bounds(0.0, 520.0),
                    viewport((row - 26) as f64),
                )
            },
        );
    }

    #[test]
    fn disabled_trail_repeated_page_up_keeps_cursor_in_viewport() {
        assert_repeated_paging_stays_in_vertical_bounds(
            logical_position(600, 0),
            bounds(0.0, 60.0),
            viewport(597.0),
            0.0,
            600.0,
            |step| {
                let row = 600 - step * 30;
                let scroll_y = (row as f64 - 3.0).max(0.0);
                (
                    logical_position(row, 0),
                    bounds(0.0, ((row as f64 - scroll_y) * 20.0) as f32),
                    viewport(scroll_y),
                )
            },
        );
    }

    #[test]
    fn disabled_trail_long_jump_during_active_animation_does_not_overshoot() {
        let mut animation = TestAnimation::disabled_trail(logical_position(0, 0), bounds(0.0, 0.0));
        animation.move_to(logical_position(1, 0), bounds(0.0, 20.0));

        let jump = animation
            .update(
                Duration::from_millis(16),
                logical_position(1000, 0),
                bounds(0.0, 520.0),
                viewport(974.0),
            )
            .unwrap();
        assert_rect_size(jump, 2.0, 20.0);
        assert_in_vertical_bounds(jump, 0.0, 540.0, "jump frame");

        animation.drive_to_completion(|frame, rect| {
            assert_rect_size(rect, 2.0, 20.0);
            assert_in_vertical_bounds(
                rect,
                0.0,
                540.0,
                &format!("frame {frame} (+{}ms)", frame * 16),
            );
        });
    }

    #[test]
    fn disabled_trail_horizontal_autoscroll_clamps_to_viewport_with_nonzero_origin() {
        let make_viewport = |scroll_x: f64| {
            let text_bounds = Bounds {
                origin: point(px(60.0), px(40.0)),
                size: size(px(800.0), px(600.0)),
            };
            CursorViewport::new(
                point(px(64.0), px(40.0)),
                text_bounds,
                Edges::default(),
                text_bounds,
                point(scroll_x, 0.0),
                point(scroll_x * 8.0, 0.0),
                px(20.0),
                px(8.0),
            )
        };

        let mut animation = TestAnimation::new(
            false,
            make_viewport(0.0),
            logical_position(0, 0),
            bounds(64.0, 40.0),
        );
        let initial = animation
            .update(
                Duration::ZERO,
                logical_position(0, 300),
                bounds(464.0, 40.0),
                make_viewport(250.0),
            )
            .unwrap();
        assert_rect_size(initial, 2.0, 20.0);
        assert!((f32::from(initial.left()) - 60.0).abs() <= GEOMETRY_EPSILON);
        assert!((f32::from(initial.top()) - 40.0).abs() <= GEOMETRY_EPSILON);

        animation.drive_to_completion(|frame, rect| {
            assert_rect_size(rect, 2.0, 20.0);
            assert_in_horizontal_bounds(rect, 60.0, 860.0, &format!("frame {frame}"));
        });
    }

    #[test]
    fn disabled_trail_horizontal_move_on_partially_visible_row_does_not_shift_vertically() {
        let mut animation = TestAnimation::new(
            false,
            viewport(0.5),
            logical_position(29, 0),
            bounds(0.0, 590.0),
        );
        let initial = animation
            .move_to(logical_position(29, 12), bounds(100.0, 590.0))
            .unwrap();
        assert_rect_size(initial, 2.0, 20.0);
        assert!((f32::from(initial.top()) - 590.0).abs() <= GEOMETRY_EPSILON);

        animation.drive_to_completion(|frame, rect| {
            assert_rect_size(rect, 2.0, 20.0);
            assert!(
                (f32::from(rect.top()) - 590.0).abs() <= GEOMETRY_EPSILON,
                "unexpected vertical shift on frame {frame}: y = {}",
                f32::from(rect.top())
            );
        });
    }

    #[test]
    fn disabled_trail_mid_animation_direction_and_width_change_does_not_invert() {
        let mut animation =
            TestAnimation::disabled_trail(logical_position(0, 0), bounds_with_width(0.0, 0.0, 8.0));
        animation.move_to(logical_position(0, 12), bounds_with_width(96.0, 0.0, 16.0));
        animation.advance(Duration::from_micros(16_655));

        let retarget = animation
            .move_to(logical_position(0, 5), bounds_with_width(40.0, 0.0, 8.0))
            .unwrap();
        let retarget_width = f32::from(retarget.size.width);
        assert!(
            retarget_width >= 8.0 - GEOMETRY_EPSILON && retarget_width <= 16.0 + GEOMETRY_EPSILON,
            "unexpected cursor width at retarget: {retarget_width}"
        );

        animation.drive_to_completion(|frame, rect| {
            let width = f32::from(rect.size.width);
            assert!(
                width >= 8.0 - GEOMETRY_EPSILON && width <= 16.0 + GEOMETRY_EPSILON,
                "cursor width inverted or out of bounds on frame {frame}: left={}, right={}, width={width}",
                f32::from(rect.left()),
                f32::from(rect.right()),
            );
        });
    }

    #[test]
    fn disabled_trail_shrinking_from_wide_cursor_and_retargeting_never_inverts() {
        let mut animation = TestAnimation::disabled_trail(
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 32.0),
        );
        animation.move_to(logical_position(0, 1), bounds_with_width(32.0, 0.0, 8.0));
        animation.advance_frames(2);

        let retarget = animation
            .move_to(logical_position(0, 2), bounds_with_width(40.0, 0.0, 16.0))
            .expect("retarget should remain active");
        let retarget_width = f32::from(retarget.size.width);
        assert_rect_size(retarget, retarget_width, 20.0);
        assert!(
            retarget_width > 8.0 && retarget_width < 16.0,
            "unexpected width at retarget: {retarget_width}"
        );

        animation.drive_to_completion(|frame, rect| {
            let width = f32::from(rect.size.width);
            assert_rect_size(rect, width, 20.0);
            assert!(
                width >= retarget_width - GEOMETRY_EPSILON && width <= 16.0 + GEOMETRY_EPSILON,
                "cursor width regressed or overshot target on frame {frame}: {width} (retarget={retarget_width})"
            );
        });
    }

    #[test]
    fn toggling_trail_while_idle_animates_with_new_mode() {
        let mut animation = TestAnimation::new(
            true,
            viewport(0.0),
            logical_position(0, 0),
            bounds(0.0, 0.0),
        );
        assert!(!animation.state.active);

        animation.trail = false;
        animation.move_to(logical_position(0, 25), bounds(200.0, 0.0));
        let rigid = animation.advance(Duration::from_millis(16)).unwrap();
        assert_rect_size(rigid, 2.0, 20.0);
        animation.drive_to_completion(|_, _| {});

        animation.trail = true;
        animation.move_to(logical_position(0, 0), bounds(0.0, 0.0));
        let stretched = animation.advance(Duration::from_millis(16)).unwrap();
        assert!(f32::from(stretched.size.width) > 10.0);
    }

    #[test]
    fn disabled_trail_repeated_page_down_with_sticky_headers_stays_below_sticky_headers() {
        assert_repeated_paging_stays_in_vertical_bounds(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            sticky_viewport(0.0, 0.0),
            60.0,
            200.0,
            |step| {
                let row = step * 10;
                (
                    logical_position(row, 0),
                    bounds(0.0, 120.0),
                    sticky_viewport((row - 6) as f64, 60.0),
                )
            },
        );
    }

    #[test]
    fn disabled_trail_sticky_header_height_change_on_scroll_does_not_snap() {
        let mut animation = TestAnimation::new(
            false,
            sticky_viewport(0.0, 0.0),
            logical_position(0, 0),
            bounds(0.0, 0.0),
        );

        let initial = animation
            .update(
                Duration::ZERO,
                logical_position(20, 0),
                bounds(0.0, 120.0),
                sticky_viewport(14.0, 60.0),
            )
            .expect("entering sticky headers on scroll should animate");
        assert!(animation.state.active);
        assert!((f32::from(initial.top()) - 60.0).abs() <= GEOMETRY_EPSILON);

        let slid = animation
            .update(
                Duration::from_millis(16),
                logical_position(20, 0),
                bounds(0.0, 110.0),
                sticky_viewport(14.5, 40.0),
            )
            .expect("sliding sticky header on scroll should not snap active animation");
        assert!(animation.state.active);
        assert!(f32::from(slid.top()) > 40.0);
    }

    #[test]
    fn disabled_trail_long_in_viewport_jump_does_not_clamp_to_max_trail_distance() {
        let wide_bounds = Bounds {
            origin: point(px(0.0), px(0.0)),
            size: size(px(2560.0), px(600.0)),
        };
        let wide_viewport = CursorViewport {
            text_bounds: wide_bounds,
            clip_bounds: wide_bounds,
            ..viewport(0.0)
        };
        let mut animation = TestAnimation::new(
            false,
            wide_viewport,
            logical_position(0, 0),
            bounds(4.0, 0.0),
        );

        let initial = animation
            .move_to(logical_position(0, 300), bounds(2404.0, 0.0))
            .expect("long jump inside wide viewport should animate");
        assert_rect_size(initial, 2.0, 20.0);
        assert!(
            (f32::from(initial.left()) - 4.0).abs() <= GEOMETRY_EPSILON,
            "cursor should start at x=4.0 without trail distance clamp, got {}",
            f32::from(initial.left())
        );

        animation.drive_to_completion(|_, _| {});
    }

    #[test]
    fn disabled_trail_long_in_viewport_retarget_does_not_overshoot_viewport() {
        let wide_bounds = Bounds {
            origin: point(px(0.0), px(0.0)),
            size: size(px(3800.0), px(600.0)),
        };
        let wide_viewport = CursorViewport {
            text_bounds: wide_bounds,
            clip_bounds: wide_bounds,
            line_height: px(8.0),
            ..viewport(0.0)
        };
        let bar = |x: f32| Bounds {
            origin: point(px(x), px(0.0)),
            size: size(px(2.0), px(8.0)),
        };

        let mut animation =
            TestAnimation::new(false, wide_viewport, logical_position(0, 0), bar(4.0));
        animation.move_to(logical_position(0, 1), bar(9.0));

        let at_retarget = animation
            .update(
                Duration::from_millis(32),
                logical_position(0, 470),
                bar(3764.0),
                wide_viewport,
            )
            .expect("long retarget inside wide viewport should animate");
        assert_rect_size(at_retarget, 2.0, 8.0);
        assert_in_horizontal_bounds(at_retarget, 4.0, 3766.0, "at retarget");

        animation.drive_to_completion(|frame, rect| {
            assert_rect_size(rect, 2.0, 8.0);
            assert_in_horizontal_bounds(rect, 4.0, 3766.0, &format!("frame {frame}"));
        });
    }

    #[test]
    fn disabled_trail_scroll_only_during_animation_constrains_to_viewport() {
        let mut animation = TestAnimation::disabled_trail(logical_position(0, 0), bounds(0.0, 0.0));
        animation.update(
            Duration::ZERO,
            logical_position(29, 0),
            bounds(0.0, 520.0),
            viewport(3.0),
        );
        animation.advance_frames(3);
        assert!(animation.state.active);

        if let Some(rect) = animation.update(
            Duration::ZERO,
            logical_position(29, 0),
            bounds(0.0, 60.0),
            viewport(26.0),
        ) {
            assert_rect_size(rect, 2.0, 20.0);
            assert_in_vertical_bounds(rect, 0.0, 600.0, "immediately after scroll-only update");
        }

        animation.drive_to_completion(|frame, rect| {
            assert_rect_size(rect, 2.0, 20.0);
            assert_in_vertical_bounds(
                rect,
                0.0,
                600.0,
                &format!("frame {frame} (+{}ms) after scroll-only update", frame * 16),
            );
        });
    }

    #[test]
    fn disabled_trail_scroll_only_constraint_preserves_velocity_on_unaffected_axis() {
        let mut animation = TestAnimation::disabled_trail(logical_position(0, 0), bounds(0.0, 0.0));
        animation.update(
            Duration::ZERO,
            logical_position(29, 25),
            bounds(200.0, 520.0),
            viewport(3.0),
        );
        animation.advance_frames(3);

        let horizontal_velocity_before_scroll =
            animation.state.rectangle_animation().horizontal.velocity;
        let vertical_velocity_before_scroll =
            animation.state.rectangle_animation().vertical.velocity;
        assert_ne!(horizontal_velocity_before_scroll, 0.0);
        assert_ne!(vertical_velocity_before_scroll, 0.0);

        let rect = animation
            .update(
                Duration::ZERO,
                logical_position(29, 25),
                bounds(200.0, 60.0),
                viewport(26.0),
            )
            .expect("diagonal animation should remain active after vertical scroll");
        assert!(f32::from(rect.top()) >= -GEOMETRY_EPSILON);
        assert_eq!(
            animation.state.rectangle_animation().horizontal.velocity,
            horizontal_velocity_before_scroll
        );
        assert_eq!(animation.state.rectangle_animation().vertical.velocity, 0.0);
    }

    #[test]
    fn disabled_trail_scroll_only_post_advance_constrains_surviving_velocity() {
        let content_origin_x = 2.98;
        let mut animation = start_horizontal_reversal_near_left_edge(content_origin_x, 0);

        let rect = animation
            .update(
                Duration::from_millis(16),
                logical_position(0, 8),
                horizontal_reversal_block(content_origin_x, 0, 8, 70.0),
                horizontal_scroll_viewport(content_origin_x, 70.0, HORIZONTAL_REVERSAL_CELL_WIDTH),
            )
            .expect("animation should stay active after horizontal scroll");
        assert_rect_size(rect, HORIZONTAL_REVERSAL_CELL_WIDTH, 20.0);
        assert_in_horizontal_bounds(
            rect,
            0.0,
            800.0,
            "after advancing surviving velocity on scroll-only frame",
        );
        assert_eq!(
            animation.state.rectangle_animation().horizontal.velocity,
            0.0
        );

        animation.drive_to_completion(|frame, rect| {
            assert_rect_size(rect, HORIZONTAL_REVERSAL_CELL_WIDTH, 20.0);
            assert_in_horizontal_bounds(rect, 0.0, 800.0, &format!("frame {frame}"));
        });
    }

    #[test]
    fn disabled_trail_post_advance_constraint_preserves_velocity_on_unaffected_axis() {
        let content_origin_x = 2.98;
        let mut unscrolled = start_horizontal_reversal_near_left_edge(content_origin_x, 10);
        let mut scrolled = unscrolled.clone();

        unscrolled
            .advance(Duration::from_millis(16))
            .expect("unscrolled animation should remain active");
        let rect = scrolled
            .update(
                Duration::from_millis(16),
                logical_position(10, 8),
                horizontal_reversal_block(content_origin_x, 10, 8, 70.0),
                horizontal_scroll_viewport(content_origin_x, 70.0, HORIZONTAL_REVERSAL_CELL_WIDTH),
            )
            .expect("scrolled animation should remain active");

        assert!(f32::from(rect.left()) >= -GEOMETRY_EPSILON);
        assert_eq!(
            scrolled.state.rectangle_animation().horizontal.velocity,
            0.0
        );
        assert_ne!(
            unscrolled.state.rectangle_animation().vertical.velocity,
            0.0
        );
        assert_eq!(
            scrolled.state.rectangle_animation().vertical.velocity,
            unscrolled.state.rectangle_animation().vertical.velocity
        );
        assert_eq!(
            scrolled.state.current_positions()[0].y,
            unscrolled.state.current_positions()[0].y
        );
    }

    #[test]
    fn disabled_trail_post_advance_clamp_at_target_edge_finishes_animation() {
        let mut animation = start_horizontal_reversal_near_left_edge(0.0, 0);

        // Scroll so column 8 lands flush with the left viewport edge (x = 0).
        let scroll_px_x = 8.0 * f64::from(HORIZONTAL_REVERSAL_CELL_WIDTH);
        let result = animation.update(
            Duration::from_millis(16),
            logical_position(0, 8),
            horizontal_reversal_block(0.0, 0, 8, scroll_px_x),
            horizontal_scroll_viewport(0.0, scroll_px_x, HORIZONTAL_REVERSAL_CELL_WIDTH),
        );
        assert!(
            result.is_none(),
            "clamping onto the target at the viewport edge should finish the animation, got {result:?}"
        );
        assert!(!animation.state.active);
        assert_eq!(animation.state.current_positions()[0].x, 0.0);
    }

    #[test]
    fn disabled_trail_narrower_block_overlaps_viewport_when_target_does() {
        for (label, start, target) in [
            (
                "left edge",
                bounds_with_width(-12.0, 0.0, 8.0),
                bounds_with_width(-12.0, 20.0, 16.0),
            ),
            (
                "right edge",
                bounds_with_width(804.0, 0.0, 8.0),
                bounds_with_width(796.0, 20.0, 16.0),
            ),
        ] {
            let mut animation = TestAnimation::disabled_trail(logical_position(0, 0), start);
            let initial = animation
                .move_to(logical_position(1, 0), target)
                .expect("vertical move should animate");
            assert!(
                f32::from(initial.right()) > GEOMETRY_EPSILON
                    && f32::from(initial.left()) < 800.0 - GEOMETRY_EPSILON,
                "{label}: cursor did not overlap viewport at start: {initial:?}"
            );

            animation.drive_to_completion(|frame, rect| {
                assert!(
                    f32::from(rect.right()) > GEOMETRY_EPSILON
                        && f32::from(rect.left()) < 800.0 - GEOMETRY_EPSILON,
                    "{label}: cursor did not overlap viewport on frame {frame}: {rect:?}"
                );
            });
        }
    }

    #[test]
    fn disabled_trail_vertical_move_on_partially_visible_column_does_not_shift_horizontally() {
        for start_x in [-12.0, 796.0] {
            let mut animation = TestAnimation::disabled_trail(
                logical_position(0, 0),
                bounds_with_width(start_x, 0.0, 16.0),
            );
            let initial = animation
                .move_to(
                    logical_position(1, 0),
                    bounds_with_width(start_x, 20.0, 16.0),
                )
                .expect("vertical move should animate");
            assert_rect_size(initial, 16.0, 20.0);
            assert!((f32::from(initial.left()) - start_x).abs() <= GEOMETRY_EPSILON);

            animation.drive_to_completion(|frame, rect| {
                assert_rect_size(rect, 16.0, 20.0);
                assert!(
                    (f32::from(rect.left()) - start_x).abs() <= GEOMETRY_EPSILON,
                    "unexpected horizontal shift on frame {frame} for x={start_x}: {}",
                    f32::from(rect.left())
                );
            });
        }
    }

    #[test]
    fn disabled_trail_viewport_insets_constrain_and_change_without_snapping() {
        struct InsetCase {
            label: &'static str,
            viewport: CursorViewport,
            start_position: LogicalCursorPosition,
            start_bounds: Bounds<Pixels>,
            target_position: LogicalCursorPosition,
            target_bounds: Bounds<Pixels>,
            horizontal: bool,
            expected_start_edge: f32,
            min_bound: f32,
            max_bound: f32,
        }

        let short_bar = |y: f32| Bounds {
            origin: point(px(10.0), px(y)),
            size: size(px(2.0), px(6.0)),
        };

        let cases = [
            InsetCase {
                label: "right inset",
                viewport: CursorViewport {
                    text_bounds: Bounds {
                        origin: point(px(0.0), px(0.0)),
                        size: size(px(600.0), px(400.0)),
                    },
                    insets: Edges {
                        right: px(90.0),
                        ..Default::default()
                    },
                    ..viewport(0.0)
                },
                start_position: logical_position(0, 200),
                start_bounds: bounds(1604.0, 0.0),
                target_position: logical_position(0, 62),
                target_bounds: bounds(500.0, 0.0),
                horizontal: true,
                expected_start_edge: 508.0,
                min_bound: 500.0,
                max_bound: 510.0,
            },
            InsetCase {
                label: "bottom inset",
                viewport: CursorViewport {
                    text_bounds: Bounds {
                        origin: point(px(0.0), px(0.0)),
                        size: size(px(600.0), px(162.0)),
                    },
                    insets: Edges {
                        bottom: px(15.0),
                        ..Default::default()
                    },
                    line_height: px(6.0),
                    ..viewport(0.0)
                },
                start_position: logical_position(26, 0),
                start_bounds: short_bar(156.0),
                target_position: logical_position(23, 0),
                target_bounds: short_bar(138.0),
                horizontal: false,
                expected_start_edge: 141.0,
                min_bound: 138.0,
                max_bound: 147.0,
            },
        ];

        for case in cases {
            let expected_width = f32::from(case.target_bounds.size.width);
            let expected_height = f32::from(case.target_bounds.size.height);
            let assert_bounds = |rect: Bounds<Pixels>, context: &str| {
                let context = format!("{}: {context}", case.label);
                if case.horizontal {
                    assert_in_horizontal_bounds(rect, case.min_bound, case.max_bound, &context);
                } else {
                    assert_in_vertical_bounds(rect, case.min_bound, case.max_bound, &context);
                }
            };

            let mut animation =
                TestAnimation::new(false, case.viewport, case.start_position, case.start_bounds);
            let initial = animation
                .move_to(case.target_position, case.target_bounds)
                .unwrap_or_else(|| panic!("{}: moving back into view should animate", case.label));
            assert_rect_size(initial, expected_width, expected_height);
            let start_edge = f32::from(if case.horizontal {
                initial.left()
            } else {
                initial.top()
            });
            assert!(
                (start_edge - case.expected_start_edge).abs() <= GEOMETRY_EPSILON,
                "{}: expected animation to start at {}, got {start_edge}",
                case.label,
                case.expected_start_edge,
            );

            let mid = animation
                .update(
                    Duration::from_millis(16),
                    case.target_position,
                    case.target_bounds,
                    CursorViewport {
                        insets: Edges::default(),
                        ..case.viewport
                    },
                )
                .unwrap_or_else(|| {
                    panic!(
                        "{}: removing inset during animation should not snap",
                        case.label
                    )
                });
            assert_bounds(mid, "after hide");

            animation.drive_to_completion(|frame, rect| {
                assert_rect_size(rect, expected_width, expected_height);
                assert_bounds(rect, &format!("frame {frame}"));
            });
        }
    }

    #[test]
    fn disabled_trail_clip_bounds_intersect_after_insets() {
        let clipped_viewport = CursorViewport {
            text_bounds: Bounds {
                origin: point(px(0.0), px(0.0)),
                size: size(px(4000.0), px(200.0)),
            },
            insets: Edges {
                top: px(20.0),
                right: px(90.0),
                ..Default::default()
            },
            clip_bounds: Bounds {
                origin: point(px(0.0), px(0.0)),
                size: size(px(800.0), px(200.0)),
            },
            ..viewport(0.0)
        };
        assert_eq!(
            clipped_viewport.visible_text_bounds(),
            Bounds {
                origin: point(px(0.0), px(20.0)),
                size: size(px(800.0), px(180.0)),
            }
        );

        let mut animation = TestAnimation::new(
            false,
            clipped_viewport,
            logical_position(0, 400),
            bounds(3200.0, 40.0),
        );
        let initial = animation
            .move_to(logical_position(0, 0), bounds(0.0, 40.0))
            .expect("moving back into clipped viewport should animate");
        assert_rect_size(initial, 2.0, 20.0);
        assert!(
            (f32::from(initial.right()) - 800.0).abs() <= GEOMETRY_EPSILON,
            "expected animation to start at clip right edge (800px), got {}",
            f32::from(initial.right())
        );
    }

    #[test]
    fn disabled_trail_reentry_insets_constrain_only_out_of_view_jumps() {
        // Nine-row viewport (9 * 23 = 207px) with an outgoing sticky header (0..42px)
        // and an incoming file header card (50..88px).
        let base_viewport = CursorViewport::new(
            point(px(0.0), px(0.0)),
            Bounds {
                origin: point(px(0.0), px(0.0)),
                size: size(px(800.0), px(207.0)),
            },
            Edges {
                top: px(42.0),
                ..Default::default()
            },
            Bounds {
                origin: point(px(0.0), px(0.0)),
                size: size(px(800.0), px(207.0)),
            },
            point(0.0, 0.0),
            point(0.0, 0.0),
            px(23.0),
            px(8.0),
        );

        let block_bounds = |y: f32| Bounds {
            origin: point(px(0.0), px(y)),
            size: size(px(8.0), px(23.0)),
        };

        // Case 1: Autoscroll moves the previous cursor out of view above while an incoming header
        // covers 50..88px above the destination at y = 115px.
        let mut down = TestAnimation::new(
            false,
            base_viewport,
            logical_position(3, 0),
            block_bounds(69.0),
        );
        let scrolled_down = CursorViewport {
            scroll_position: point(0.0, 6.0),
            scroll_pixel_position: point(0.0, 138.0),
            ..base_viewport
        }
        .with_reentry_vertical_insets(px(88.0), Pixels::ZERO);

        let initial = down
            .update(
                Duration::ZERO,
                logical_position(11, 0),
                block_bounds(115.0),
                scrolled_down,
            )
            .expect("page down across incoming header should animate");
        assert!(
            (f32::from(initial.top()) - 88.0).abs() <= GEOMETRY_EPSILON,
            "expected starting top at incoming header bottom (88px), got {}",
            f32::from(initial.top())
        );

        // Repeated Page Down every 34ms with 17ms frames should never place the animated cursor
        // behind the incoming header (50..88px).
        for step in 1..=20 {
            let mid = down
                .advance(Duration::from_millis(17))
                .expect("mid-frame should remain active");
            assert!(
                f32::from(mid.top()) >= 88.0 - GEOMETRY_EPSILON,
                "step {step} mid-frame top ({}) fell behind incoming header",
                f32::from(mid.top())
            );

            let next_scroll_rows = 6.0 + step as f64 * 8.0;
            let next_viewport = CursorViewport {
                scroll_position: point(0.0, next_scroll_rows),
                scroll_pixel_position: point(0.0, next_scroll_rows * 23.0),
                ..base_viewport
            }
            .with_reentry_vertical_insets(px(88.0), Pixels::ZERO);
            let next = down
                .update(
                    Duration::from_millis(17),
                    logical_position(11 + step * 8, 0),
                    block_bounds(115.0),
                    next_viewport,
                )
                .expect("repeated page down should remain active");
            assert!(
                f32::from(next.top()) >= 88.0 - GEOMETRY_EPSILON,
                "step {step} page-down frame top ({}) fell behind incoming header",
                f32::from(next.top())
            );
        }

        // Case 2: Autoscroll moves the previous cursor out of view below while an incoming header
        // covers 142..180px below the destination at y = 46px.
        let mut up = TestAnimation::new(
            false,
            CursorViewport {
                scroll_position: point(0.0, 8.0),
                scroll_pixel_position: point(0.0, 184.0),
                ..base_viewport
            },
            logical_position(15, 0),
            block_bounds(161.0),
        );
        let scrolled_up =
            base_viewport.with_reentry_vertical_insets(Pixels::ZERO, px(207.0 - 142.0));
        let initial_up = up
            .update(
                Duration::ZERO,
                logical_position(2, 0),
                block_bounds(46.0),
                scrolled_up,
            )
            .expect("page up across incoming header should animate");
        assert!(
            (f32::from(initial_up.bottom()) - 142.0).abs() <= GEOMETRY_EPSILON,
            "expected starting bottom at incoming header top (142px), got {}",
            f32::from(initial_up.bottom())
        );

        // Case 3: Moving across an inline header without autoscroll moving the previous cursor out
        // of view should animate from the previous on-screen position rather than jumping to the
        // incoming header edge.
        let mut in_view = TestAnimation::new(
            false,
            base_viewport,
            logical_position(2, 0),
            block_bounds(46.0),
        );
        let in_view_target_viewport =
            base_viewport.with_reentry_vertical_insets(px(111.0), Pixels::ZERO);
        let initial_in_view = in_view
            .update(
                Duration::ZERO,
                logical_position(5, 0),
                block_bounds(115.0),
                in_view_target_viewport,
            )
            .expect("in-view move across header should animate");
        assert!(
            (f32::from(initial_in_view.top()) - 46.0).abs() <= GEOMETRY_EPSILON,
            "in-view move should start at previous visible top (46px), got {}",
            f32::from(initial_in_view.top())
        );
    }

    #[test]
    fn disabled_trail_inline_header_occlusion_applies_reentry_constraint() {
        let base_viewport = CursorViewport::new(
            point(px(0.0), px(0.0)),
            Bounds {
                origin: point(px(0.0), px(0.0)),
                size: size(px(800.0), px(690.0)),
            },
            Edges {
                top: px(42.0),
                ..Default::default()
            },
            Bounds {
                origin: point(px(0.0), px(0.0)),
                size: size(px(800.0), px(690.0)),
            },
            point(0.0, 0.0),
            point(0.0, 0.0),
            px(23.0),
            px(8.0),
        );
        let block_bounds = |y: f32| Bounds {
            origin: point(px(0.0), px(y)),
            size: size(px(8.0), px(23.0)),
        };

        // Case 1: 30-row multibuffer of one-line files (each 3 rows = 69px: 2-row header card
        // padded by 4px + 1 text line). Repeatedly moving down at 33ms/frame keeps target at
        // y = 598px and must never leave the animated cursor completely behind any inline header.
        let headers: Vec<Range<Pixels>> = (0..10)
            .map(|file_index| {
                let header_top = file_index as f32 * 69.0;
                px(header_top + 4.0)..px(header_top + 42.0)
            })
            .collect();
        let mut down = TestAnimation::new(
            false,
            base_viewport,
            logical_position(26, 0),
            block_bounds(598.0),
        );
        for step in 1..=30 {
            let scroll_rows = step as f64 * 3.0;
            let step_viewport = CursorViewport {
                scroll_position: point(0.0, scroll_rows),
                scroll_pixel_position: point(0.0, scroll_rows * 23.0),
                ..base_viewport
            }
            .with_reentry_vertical_insets(px(594.0), Pixels::ZERO);
            let rect = down
                .update_with_inline_headers(
                    Duration::from_millis(33),
                    logical_position(26 + step * 3, 0),
                    block_bounds(598.0),
                    step_viewport,
                    &headers,
                )
                .expect("repeated move down should animate");
            let covered = headers.iter().find(|header| {
                f32::from(rect.top()) >= f32::from(header.start) - GEOMETRY_EPSILON
                    && f32::from(rect.bottom()) <= f32::from(header.end) + GEOMETRY_EPSILON
            });
            assert!(
                covered.is_none(),
                "step {step}: animated cursor ({}..{}) was completely covered by header {covered:?}",
                f32::from(rect.top()),
                f32::from(rect.bottom()),
            );
        }

        // Case 2: Upward move where scroll translates the previous cursor completely behind an
        // inline header below the destination constrains to the nearest header top below target.
        let up_headers = [px(142.0)..px(180.0), px(280.0)..px(318.0)];
        let mut up = TestAnimation::new(
            false,
            CursorViewport {
                scroll_position: point(0.0, 10.0),
                scroll_pixel_position: point(0.0, 230.0),
                ..base_viewport
            },
            logical_position(20, 0),
            block_bounds(220.0),
        );
        let scrolled_up = CursorViewport {
            scroll_position: point(0.0, 7.0),
            scroll_pixel_position: point(0.0, 161.0),
            ..base_viewport
        }
        .with_reentry_vertical_insets(Pixels::ZERO, px(690.0 - 142.0));
        // Translated previous cursor is 220 + 69 = 289..312, completely inside 280..318.
        let initial_up = up
            .update_with_inline_headers(
                Duration::ZERO,
                logical_position(12, 0),
                block_bounds(115.0),
                scrolled_up,
                &up_headers,
            )
            .expect("upward move should animate");
        assert!(
            (f32::from(initial_up.bottom()) - 142.0).abs() <= GEOMETRY_EPSILON,
            "expected upward re-entry bottom at 142px, got {}",
            f32::from(initial_up.bottom())
        );

        // Case 3: Non-scrolling in-view move across multiple inline headers should not jump
        // mid-flight to the final header's edge when crossing an intermediate header.
        let in_view_headers = [
            px(73.0)..px(111.0),
            px(142.0)..px(180.0),
            px(211.0)..px(249.0),
        ];
        let mut in_view = TestAnimation::new(
            false,
            base_viewport,
            logical_position(2, 0),
            block_bounds(46.0),
        );
        let in_view_viewport = base_viewport.with_reentry_vertical_insets(px(249.0), Pixels::ZERO);
        let initial_in_view = in_view
            .update_with_inline_headers(
                Duration::ZERO,
                logical_position(11, 0),
                block_bounds(253.0),
                in_view_viewport,
                &in_view_headers,
            )
            .expect("in-view move should animate");
        assert!(
            (f32::from(initial_in_view.top()) - 46.0).abs() <= GEOMETRY_EPSILON,
            "expected in-view move to start at 46px, got {}",
            f32::from(initial_in_view.top())
        );
        let frame_1 = in_view
            .update_with_inline_headers(
                Duration::from_millis(16),
                logical_position(11, 0),
                block_bounds(253.0),
                in_view_viewport,
                &in_view_headers,
            )
            .expect("in-view move frame 1 should remain active");
        assert!(
            f32::from(frame_1.top()) < 150.0,
            "non-scrolling in-view glide should not jump to final header edge (249px), got {}",
            f32::from(frame_1.top())
        );

        // Case 4: Scroll-only frame pushing an active cursor behind an inline header constrains
        // it to the destination side of the nearest file header.
        let mut scroll_only = TestAnimation::new(
            false,
            base_viewport,
            logical_position(26, 0),
            block_bounds(598.0),
        );
        let _ = scroll_only.update_with_inline_headers(
            Duration::ZERO,
            logical_position(29, 0),
            block_bounds(598.0),
            CursorViewport {
                scroll_position: point(0.0, 3.0),
                scroll_pixel_position: point(0.0, 69.0),
                ..base_viewport
            }
            .with_reentry_vertical_insets(px(594.0), Pixels::ZERO),
            &headers,
        );
        // Active cursor is at 529..552; scrolling down 100px translates it to 429..452
        // (completely inside 418..456) while target shifts with scroll to 498..521.
        let scrolled_only_headers = [px(418.0)..px(456.0), px(460.0)..px(494.0)];
        let constrained = scroll_only
            .update_with_inline_headers(
                Duration::ZERO,
                logical_position(29, 0),
                block_bounds(498.0),
                CursorViewport {
                    scroll_position: point(0.0, 3.0 + 100.0 / 23.0),
                    scroll_pixel_position: point(0.0, 169.0),
                    ..base_viewport
                }
                .with_reentry_vertical_insets(px(494.0), Pixels::ZERO),
                &scrolled_only_headers,
            )
            .expect("scroll-only constraint should keep animation active");
        assert!(
            (f32::from(constrained.top()) - 494.0).abs() <= GEOMETRY_EPSILON,
            "expected scroll-only occluded cursor to re-enter at 494px, got {}",
            f32::from(constrained.top())
        );

        // Case 5: Partially covered cursor (sticking out above an inline header) is not clamped.
        let partial_headers = [px(490.0)..px(528.0)];
        let mut partial = TestAnimation::new(
            false,
            base_viewport,
            logical_position(25, 0),
            block_bounds(550.0),
        );
        let partial_viewport = CursorViewport {
            scroll_position: point(0.0, 3.0),
            scroll_pixel_position: point(0.0, 69.0),
            ..base_viewport
        }
        .with_reentry_vertical_insets(px(594.0), Pixels::ZERO);
        // Translated previous cursor is 550 - 69 = 481..504 (9px visible above 490..528).
        let partial_initial = partial
            .update_with_inline_headers(
                Duration::ZERO,
                logical_position(28, 0),
                block_bounds(598.0),
                partial_viewport,
                &partial_headers,
            )
            .expect("partially visible cursor should animate");
        assert!(
            (f32::from(partial_initial.top()) - 481.0).abs() <= GEOMETRY_EPSILON,
            "partially visible cursor should remain at 481px, got {}",
            f32::from(partial_initial.top())
        );
    }

    #[test]
    fn disabled_trail_partially_visible_cursor_uses_viewport_constraint_not_header_reentry() {
        let viewport_with_height = |height: f32, top_inset: f32| {
            let bounds = Bounds {
                origin: point(px(0.0), px(0.0)),
                size: size(px(800.0), px(height)),
            };
            CursorViewport::new(
                point(px(0.0), px(0.0)),
                bounds,
                Edges {
                    top: px(top_inset),
                    ..Default::default()
                },
                bounds,
                point(0.0, 0.0),
                point(0.0, 0.0),
                px(23.0),
                px(8.0),
            )
        };
        let block_bounds = |y: f32| Bounds {
            origin: point(px(0.0), px(y)),
            size: size(px(8.0), px(23.0)),
        };

        // Case 1: Click from y = 184px to y = 69px across a file header occupying y = 96..134px,
        // with editor height 206px (1px clipped at the bottom, 22px visible). Should use ordinary
        // viewport clamping (183px) rather than jumping 111px to header re-entry (73px).
        let bottom_clipped_viewport = viewport_with_height(206.0, 0.0);
        let mut bottom_clipped = TestAnimation::new(
            false,
            bottom_clipped_viewport,
            logical_position(8, 0),
            block_bounds(184.0),
        );
        let bottom_clipped_target_viewport =
            bottom_clipped_viewport.with_reentry_vertical_insets(Pixels::ZERO, px(206.0 - 96.0));
        let initial_bottom_clipped = bottom_clipped
            .update_with_inline_headers(
                Duration::ZERO,
                logical_position(3, 0),
                block_bounds(69.0),
                bottom_clipped_target_viewport,
                &[px(96.0)..px(134.0)],
            )
            .expect("partially visible bottom-clipped cursor should animate");
        assert!(
            (f32::from(initial_bottom_clipped.top()) - 183.0).abs() <= GEOMETRY_EPSILON,
            "expected ordinary viewport clamp to 183px, got {}",
            f32::from(initial_bottom_clipped.top())
        );

        // Case 2: Same click when editor height is 184px (previous cursor 184..207 is 0px visible,
        // fully hidden below viewport) should still use the header re-entry constraint (73px).
        let bottom_hidden_viewport = viewport_with_height(184.0, 0.0);
        let mut bottom_hidden = TestAnimation::new(
            false,
            bottom_hidden_viewport,
            logical_position(8, 0),
            block_bounds(184.0),
        );
        let bottom_hidden_target_viewport =
            bottom_hidden_viewport.with_reentry_vertical_insets(Pixels::ZERO, px(184.0 - 96.0));
        let initial_bottom_hidden = bottom_hidden
            .update_with_inline_headers(
                Duration::ZERO,
                logical_position(3, 0),
                block_bounds(69.0),
                bottom_hidden_target_viewport,
                &[px(96.0)..px(134.0)],
            )
            .expect("fully hidden cursor below viewport should animate");
        assert!(
            (f32::from(initial_bottom_hidden.top()) - 73.0).abs() <= GEOMETRY_EPSILON,
            "expected header re-entry start at 73px for fully hidden cursor, got {}",
            f32::from(initial_bottom_hidden.top())
        );

        // Case 3: Previous cursor clipped by 1px behind a sticky header (y = 41..64 with top inset
        // 42px -> 22px visible) clicking down to y = 115px across header 73..111px should use the
        // ordinary viewport clamp (42px) rather than jumping to header re-entry (111px).
        let top_clipped_viewport = viewport_with_height(207.0, 42.0);
        let mut top_clipped = TestAnimation::new(
            false,
            top_clipped_viewport,
            logical_position(2, 0),
            block_bounds(41.0),
        );
        let top_clipped_target_viewport =
            top_clipped_viewport.with_reentry_vertical_insets(px(111.0), Pixels::ZERO);
        let initial_top_clipped = top_clipped
            .update_with_inline_headers(
                Duration::ZERO,
                logical_position(5, 0),
                block_bounds(115.0),
                top_clipped_target_viewport,
                &[px(73.0)..px(111.0)],
            )
            .expect("partially visible top-clipped cursor should animate");
        assert!(
            (f32::from(initial_top_clipped.top()) - 42.0).abs() <= GEOMETRY_EPSILON,
            "expected ordinary viewport clamp to 42px, got {}",
            f32::from(initial_top_clipped.top())
        );

        // Case 4: Previous cursor completely behind sticky header (y = 19..42 with top inset 42px,
        // 0px visible) should use the header re-entry constraint (111px).
        let mut top_hidden = TestAnimation::new(
            false,
            top_clipped_viewport,
            logical_position(1, 0),
            block_bounds(19.0),
        );
        let initial_top_hidden = top_hidden
            .update_with_inline_headers(
                Duration::ZERO,
                logical_position(5, 0),
                block_bounds(115.0),
                top_clipped_target_viewport,
                &[px(73.0)..px(111.0)],
            )
            .expect("fully hidden cursor above sticky header should animate");
        assert!(
            (f32::from(initial_top_hidden.top()) - 111.0).abs() <= GEOMETRY_EPSILON,
            "expected header re-entry start at 111px for fully hidden cursor, got {}",
            f32::from(initial_top_hidden.top())
        );

        // Case 5: Cursor partially behind sticky header (y = 35..58, top inset 42px) with its
        // remaining visible span (42..58) completely covered by an inline header (38..76px) is
        // still fully hidden and should use header re-entry (111px).
        let mut compound_hidden = TestAnimation::new(
            false,
            top_clipped_viewport,
            logical_position(1, 0),
            block_bounds(35.0),
        );
        let initial_compound_hidden = compound_hidden
            .update_with_inline_headers(
                Duration::ZERO,
                logical_position(5, 0),
                block_bounds(115.0),
                top_clipped_target_viewport,
                &[px(38.0)..px(76.0), px(73.0)..px(111.0)],
            )
            .expect("compound fully hidden cursor should animate");
        assert!(
            (f32::from(initial_compound_hidden.top()) - 111.0).abs() <= GEOMETRY_EPSILON,
            "expected header re-entry start at 111px for compound hidden cursor, got {}",
            f32::from(initial_compound_hidden.top())
        );
    }

    #[test]
    fn disabled_trail_inline_header_constraint_persists_between_autoscroll_frames() {
        let viewport_bounds = Bounds {
            origin: point(px(0.0), px(0.0)),
            size: size(px(800.0), px(690.0)),
        };
        let base_viewport = CursorViewport::new(
            point(px(0.0), px(0.0)),
            viewport_bounds,
            Edges::default(),
            viewport_bounds,
            point(0.0, 0.0),
            point(0.0, 0.0),
            px(23.0),
            px(8.0),
        );
        let block_bounds = |x: f32, y: f32| Bounds {
            origin: point(px(x), px(y)),
            size: size(px(8.0), px(23.0)),
        };
        // 30-row multibuffer of one-line files (each 3 rows = 69px: 2-row header card padded by
        // 4px + 1 text line). Target stays at y = 598px with nearest header above at 556..594px.
        let headers: Vec<Range<Pixels>> = (0..10)
            .map(|file_index| {
                let header_top = file_index as f32 * 69.0;
                px(header_top + 4.0)..px(header_top + 42.0)
            })
            .collect();
        let is_covered = |bounds: Bounds<Pixels>| {
            headers.iter().any(|header| {
                f32::from(bounds.top()) >= f32::from(header.start) - GEOMETRY_EPSILON
                    && f32::from(bounds.bottom()) <= f32::from(header.end) + GEOMETRY_EPSILON
            })
        };

        // Case 1: 30 repeated move-down steps 64ms apart with 16ms frames (4 frames per step).
        let mut animation = TestAnimation::new(
            false,
            base_viewport,
            logical_position(26, 0),
            block_bounds(0.0, 598.0),
        );
        let mut active_intervening_frames = 0;
        for step in 1..=30 {
            let scroll_rows = step as f64 * 3.0;
            let step_viewport = CursorViewport {
                scroll_position: point(0.0, scroll_rows),
                scroll_pixel_position: point(0.0, scroll_rows * 23.0),
                ..base_viewport
            }
            .with_reentry_vertical_insets(px(594.0), Pixels::ZERO);
            let step_position = logical_position(26 + step * 3, 0);
            let step_elapsed = if step == 1 {
                Duration::ZERO
            } else {
                Duration::from_millis(16)
            };
            let initial = animation
                .update_with_inline_headers(
                    step_elapsed,
                    step_position,
                    block_bounds(0.0, 598.0),
                    step_viewport,
                    &headers,
                )
                .expect("scrolled move down should animate");
            assert!(
                !is_covered(initial),
                "step {step} frame 0 should not be covered by inline header: {initial:?}"
            );

            for frame in 1..=3 {
                if let Some(bounds) = animation.update_with_inline_headers(
                    Duration::from_millis(16),
                    step_position,
                    block_bounds(0.0, 598.0),
                    step_viewport,
                    &headers,
                ) {
                    active_intervening_frames += 1;
                    assert!(
                        !is_covered(bounds),
                        "step {step} frame {frame} (no scroll) should not be covered by inline header: {bounds:?}"
                    );
                }
            }
        }
        assert!(
            active_intervening_frames > 0,
            "expected intervening non-scrolling frames to remain active"
        );

        // Case 2: Horizontal retarget on the same row mid-flight during a vertical-autoscroll
        // animation preserves the inline-header constraint.
        let scrolled_viewport = CursorViewport {
            scroll_position: point(0.0, 3.0),
            scroll_pixel_position: point(0.0, 69.0),
            ..base_viewport
        }
        .with_reentry_vertical_insets(px(594.0), Pixels::ZERO);
        let mut horizontal_retarget = TestAnimation::new(
            false,
            base_viewport,
            logical_position(26, 0),
            block_bounds(0.0, 598.0),
        );
        horizontal_retarget
            .update_with_inline_headers(
                Duration::ZERO,
                logical_position(29, 0),
                block_bounds(0.0, 598.0),
                scrolled_viewport,
                &headers,
            )
            .expect("scrolled move down should animate");
        let after_right = horizontal_retarget
            .update_with_inline_headers(
                Duration::from_millis(16),
                logical_position(29, 1),
                block_bounds(8.0, 598.0),
                scrolled_viewport,
                &headers,
            )
            .expect("horizontal retarget during autoscroll should stay active");
        assert!(
            !is_covered(after_right),
            "horizontal retarget frame should not be covered by inline header: {after_right:?}"
        );
        for frame in 2..=4 {
            if let Some(bounds) = horizontal_retarget.update_with_inline_headers(
                Duration::from_millis(16),
                logical_position(29, 1),
                block_bounds(8.0, 598.0),
                scrolled_viewport,
                &headers,
            ) {
                assert!(
                    !is_covered(bounds),
                    "horizontal retarget frame {frame} should not be covered by inline header: {bounds:?}"
                );
            }
        }

        // Case 3: Ordinary in-view movement across a header (no scroll) remains unconstrained.
        let mut in_view = TestAnimation::new(
            false,
            scrolled_viewport,
            logical_position(26, 0),
            block_bounds(0.0, 529.0),
        );
        in_view
            .update_with_inline_headers(
                Duration::ZERO,
                logical_position(29, 0),
                block_bounds(0.0, 598.0),
                scrolled_viewport,
                &headers,
            )
            .expect("in-view move across header should animate");
        let mut saw_covered_in_view = false;
        for _ in 1..=4 {
            if let Some(bounds) = in_view.update_with_inline_headers(
                Duration::from_millis(16),
                logical_position(29, 0),
                block_bounds(0.0, 598.0),
                scrolled_viewport,
                &headers,
            ) && is_covered(bounds)
            {
                saw_covered_in_view = true;
                break;
            }
        }
        assert!(
            saw_covered_in_view,
            "expected ordinary in-view movement across header to remain unconstrained"
        );
    }

    #[test]
    fn disabled_trail_horizontal_scroll_and_retarget_do_not_trigger_vertical_header_reentry() {
        let viewport_bounds = Bounds {
            origin: point(px(0.0), px(0.0)),
            size: size(px(800.0), px(690.0)),
        };
        let viewport = CursorViewport::new(
            point(px(0.0), px(0.0)),
            viewport_bounds,
            Edges::default(),
            viewport_bounds,
            point(0.0, 0.0),
            point(0.0, 0.0),
            px(23.0),
            px(8.0),
        );
        let block_bounds = |x: f32, y: f32| Bounds {
            origin: point(px(x), px(y)),
            size: size(px(8.0), px(23.0)),
        };
        let inline_headers = [
            px(73.0)..px(111.0),
            px(142.0)..px(180.0),
            px(418.0)..px(456.0),
        ];
        let target_viewport = viewport.with_reentry_vertical_insets(px(456.0), Pixels::ZERO);

        // Case 1: 1px horizontal scroll at 16ms while crossing the first intermediate header.
        let mut hscroll = TestAnimation::new(
            false,
            viewport,
            logical_position(0, 0),
            block_bounds(0.0, 46.0),
        );
        hscroll.update_with_inline_headers(
            Duration::ZERO,
            logical_position(6, 0),
            block_bounds(0.0, 460.0),
            target_viewport,
            &inline_headers,
        );
        let after_hscroll = hscroll
            .update_with_inline_headers(
                Duration::from_millis(16),
                logical_position(6, 0),
                block_bounds(-1.0, 460.0),
                CursorViewport {
                    scroll_position: point(1.0 / 8.0, 0.0),
                    scroll_pixel_position: point(1.0, 0.0),
                    ..target_viewport
                },
                &inline_headers,
            )
            .expect("animation should remain active after horizontal scroll");

        // Case 2: Advance 16ms into header 73..111, then retarget 1 column right at 32ms without
        // scrolling.
        let mut retarget = TestAnimation::new(
            false,
            viewport,
            logical_position(0, 0),
            block_bounds(0.0, 46.0),
        );
        retarget.update_with_inline_headers(
            Duration::ZERO,
            logical_position(6, 0),
            block_bounds(0.0, 460.0),
            target_viewport,
            &inline_headers,
        );
        let at_16ms = retarget
            .update_with_inline_headers(
                Duration::from_millis(16),
                logical_position(6, 0),
                block_bounds(0.0, 460.0),
                target_viewport,
                &inline_headers,
            )
            .expect("animation should be active at 16ms");
        assert!(
            f32::from(at_16ms.top()) >= 73.0 - GEOMETRY_EPSILON
                && f32::from(at_16ms.bottom()) <= 111.0 + GEOMETRY_EPSILON,
            "expected cursor to be inside first intermediate header at 16ms, got {at_16ms:?}"
        );
        let after_retarget = retarget
            .update_with_inline_headers(
                Duration::from_millis(16),
                logical_position(6, 1),
                block_bounds(8.0, 460.0),
                target_viewport,
                &inline_headers,
            )
            .expect("animation should remain active after retargeting right at 32ms");

        assert!(
            (f32::from(after_hscroll.top()) - f32::from(at_16ms.top())).abs() <= GEOMETRY_EPSILON,
            "1px horizontal scroll should preserve vertical progress ({:?}), got {after_hscroll:?}",
            at_16ms.top()
        );
        assert!(
            f32::from(after_retarget.top()) < 300.0,
            "moving 1 column right at 32ms without scrolling should not jump vertically to header re-entry (456px): {after_retarget:?}"
        );
    }
}
