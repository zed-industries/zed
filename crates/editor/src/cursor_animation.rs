// Cursor animation physics adapted from vscode-neovide-cursor:
// https://github.com/LengineerC/vscode-neovide-cursor
//
// Copyright (c) 2025 LengineerC
// Licensed under the MIT License:
// https://github.com/LengineerC/vscode-neovide-cursor/blob/main/LICENSE

use collections::HashMap;
use gpui::{Bounds, Pixels, Point, point, px, size};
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LogicalCursorPosition {
    pub row: u32,
    pub column: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CursorViewport {
    content_origin: Point<Pixels>,
    text_bounds: Bounds<Pixels>,
    sticky_header_height: Pixels,
    scroll_position: Point<f64>,
    scroll_pixel_position: Point<f64>,
    line_height: Pixels,
    em_advance: Pixels,
}

impl CursorViewport {
    pub(crate) fn new(
        content_origin: Point<Pixels>,
        text_bounds: Bounds<Pixels>,
        sticky_header_height: Pixels,
        scroll_position: Point<f64>,
        scroll_pixel_position: Point<f64>,
        line_height: Pixels,
        em_advance: Pixels,
    ) -> Self {
        Self {
            content_origin,
            text_bounds,
            sticky_header_height,
            scroll_position,
            scroll_pixel_position,
            line_height,
            em_advance,
        }
    }

    fn is_finite(self) -> bool {
        f32::from(self.content_origin.x).is_finite()
            && f32::from(self.content_origin.y).is_finite()
            && f32::from(self.text_bounds.origin.x).is_finite()
            && f32::from(self.text_bounds.origin.y).is_finite()
            && f32::from(self.text_bounds.size.width).is_finite()
            && f32::from(self.text_bounds.size.height).is_finite()
            && f32::from(self.sticky_header_height).is_finite()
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

    fn visible_text_bounds(self) -> Bounds<Pixels> {
        let top_inset = self
            .sticky_header_height
            .max(Pixels::ZERO)
            .min(self.text_bounds.size.height);
        Bounds {
            origin: point(
                self.text_bounds.origin.x,
                self.text_bounds.origin.y + top_inset,
            ),
            size: size(
                self.text_bounds.size.width,
                (self.text_bounds.size.height - top_inset).max(Pixels::ZERO),
            ),
        }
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

    fn center(self) -> AnimationPoint {
        AnimationPoint {
            x: self.origin.x + self.width / 2.0,
            y: self.origin.y + self.height / 2.0,
        }
    }

    #[cfg(test)]
    fn corners(self) -> [AnimationPoint; 4] {
        let center = self.center();
        let half_width = self.width / 2.0;
        let half_height = self.height / 2.0;
        [
            AnimationPoint {
                x: center.x - half_width,
                y: center.y - half_height,
            },
            AnimationPoint {
                x: center.x + half_width,
                y: center.y - half_height,
            },
            AnimationPoint {
                x: center.x + half_width,
                y: center.y + half_height,
            },
            AnimationPoint {
                x: center.x - half_width,
                y: center.y + half_height,
            },
        ]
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
    current_center: AnimationPoint,
    target_center: AnimationPoint,
    current_width: f32,
    target_width: f32,
    current_height: f32,
    target_height: f32,
    horizontal_animation: DampedSpringAnimation,
    vertical_animation: DampedSpringAnimation,
    width_animation: DampedSpringAnimation,
    height_animation: DampedSpringAnimation,
    animation_length: f32,
}

impl RectangleAnimation {
    fn snap(&mut self, geometry: CursorGeometry) {
        let center = geometry.center();
        self.current_center = center;
        self.target_center = center;
        self.current_width = geometry.width;
        self.target_width = geometry.width;
        self.current_height = geometry.height;
        self.target_height = geometry.height;
        self.horizontal_animation.reset();
        self.vertical_animation.reset();
        self.width_animation.reset();
        self.height_animation.reset();
    }

    fn translate(&mut self, delta: AnimationPoint) {
        self.current_center = self.current_center + delta;
        self.target_center = self.target_center + delta;
    }

    fn reset(&mut self) {
        self.horizontal_animation.reset();
        self.vertical_animation.reset();
        self.width_animation.reset();
        self.height_animation.reset();
    }

    fn constrain_to_viewport(&mut self, viewport: CursorViewport, target_geometry: CursorGeometry) {
        let half_width = self.current_width / 2.0;
        let half_height = self.current_height / 2.0;
        let min_x = self.current_center.x - half_width;
        let min_y = self.current_center.y - half_height;

        let visible_bounds = viewport.visible_text_bounds();
        // Expand the viewport bounds to include the target so moving on a partially
        // visible edge row or column does not introduce a spurious perpendicular shift.
        let allowed_left = f32::from(visible_bounds.left()).min(target_geometry.origin.x);
        let allowed_right =
            f32::from(visible_bounds.right()).max(target_geometry.origin.x + target_geometry.width);
        let allowed_top = f32::from(visible_bounds.top()).min(target_geometry.origin.y);
        let allowed_bottom = f32::from(visible_bounds.bottom())
            .max(target_geometry.origin.y + target_geometry.height);

        let min_origin_x = allowed_left.min(allowed_right - self.current_width);
        let max_origin_x = allowed_left.max(allowed_right - self.current_width);
        let clamped_min_x = min_x.clamp(min_origin_x, max_origin_x);

        let min_origin_y = allowed_top.min(allowed_bottom - self.current_height);
        let max_origin_y = allowed_top.max(allowed_bottom - self.current_height);
        let clamped_min_y = min_y.clamp(min_origin_y, max_origin_y);

        if clamped_min_x != min_x {
            self.current_center.x = clamped_min_x + half_width;
            self.horizontal_animation.position = self.target_center.x - self.current_center.x;
            self.horizontal_animation.velocity = 0.0;
        }
        if clamped_min_y != min_y {
            self.current_center.y = clamped_min_y + half_height;
            self.vertical_animation.position = self.target_center.y - self.current_center.y;
            self.vertical_animation.velocity = 0.0;
        }
    }

    fn retarget(
        &mut self,
        previous_geometry: CursorGeometry,
        geometry: CursorGeometry,
        viewport: CursorViewport,
    ) -> bool {
        self.constrain_to_viewport(viewport, geometry);
        let previous_center = previous_geometry.center();
        let target_center = geometry.center();
        let horizontal_jump =
            (target_center.x - previous_center.x) / geometry.width.max(f32::EPSILON);
        let vertical_jump =
            (target_center.y - previous_center.y) / geometry.height.max(f32::EPSILON);
        self.animation_length = base_animation_length(horizontal_jump, vertical_jump);

        if self.animation_length > ANIMATION_RESET_THRESHOLD_SECONDS {
            self.horizontal_animation.reset();
            self.vertical_animation.reset();
            self.width_animation.reset();
            self.height_animation.reset();
        } else {
            // Reset size velocity when the target dimension changes so mid-flight reversals
            // stay monotonic between the current and target sizes and can never invert.
            if !nearly_equal(self.target_width, geometry.width) {
                self.width_animation.reset();
            }
            if !nearly_equal(self.target_height, geometry.height) {
                self.height_animation.reset();
            }
        }

        self.target_center = target_center;
        self.target_width = geometry.width;
        self.target_height = geometry.height;
        self.horizontal_animation.position = target_center.x - self.current_center.x;
        self.vertical_animation.position = target_center.y - self.current_center.y;
        self.width_animation.position = geometry.width - self.current_width;
        self.height_animation.position = geometry.height - self.current_height;

        self.horizontal_animation.position != 0.0
            || self.vertical_animation.position != 0.0
            || self.width_animation.position != 0.0
            || self.height_animation.position != 0.0
    }

    fn is_active(&self) -> bool {
        self.horizontal_animation.position.abs() + self.width_animation.position.abs() * 0.5
            > CORNER_ACTIVE_DISTANCE
            || self.vertical_animation.position.abs() + self.height_animation.position.abs() * 0.5
                > CORNER_ACTIVE_DISTANCE
    }

    fn update(&mut self, elapsed_seconds: f32) -> bool {
        self.horizontal_animation
            .update(elapsed_seconds, self.animation_length);
        self.vertical_animation
            .update(elapsed_seconds, self.animation_length);
        self.width_animation
            .update(elapsed_seconds, self.animation_length);
        self.height_animation
            .update(elapsed_seconds, self.animation_length);
        self.current_center = AnimationPoint {
            x: self.target_center.x - self.horizontal_animation.position,
            y: self.target_center.y - self.vertical_animation.position,
        };
        self.current_width = (self.target_width - self.width_animation.position).max(f32::EPSILON);
        self.current_height =
            (self.target_height - self.height_animation.position).max(f32::EPSILON);

        self.is_active()
    }

    fn corners(&self) -> [AnimationPoint; 4] {
        let half_width = self.current_width / 2.0;
        let half_height = self.current_height / 2.0;
        [
            AnimationPoint {
                x: self.current_center.x - half_width,
                y: self.current_center.y - half_height,
            },
            AnimationPoint {
                x: self.current_center.x + half_width,
                y: self.current_center.y - half_height,
            },
            AnimationPoint {
                x: self.current_center.x + half_width,
                y: self.current_center.y + half_height,
            },
            AnimationPoint {
                x: self.current_center.x - half_width,
                y: self.current_center.y + half_height,
            },
        ]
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

    fn snap_to(geometry: CursorGeometry, trail: bool) -> Self {
        if trail {
            let mut animation = Self::new_trail();
            animation.snap(geometry);
            animation
        } else {
            let mut rectangle = RectangleAnimation::default();
            rectangle.snap(geometry);
            Self::Rectangle(rectangle)
        }
    }

    fn snap(&mut self, geometry: CursorGeometry) {
        match self {
            Self::Trail(corners) => {
                for corner in corners {
                    corner.snap(geometry);
                }
            }
            Self::Rectangle(rectangle) => rectangle.snap(geometry),
        }
    }

    fn translate(&mut self, delta: AnimationPoint) {
        match self {
            Self::Trail(corners) => {
                for corner in corners {
                    corner.current_position = corner.current_position + delta;
                    corner.target_position = corner.target_position + delta;
                }
            }
            Self::Rectangle(rectangle) => rectangle.translate(delta),
        }
    }

    fn reset(&mut self) {
        match self {
            Self::Trail(corners) => {
                for corner in corners {
                    corner.horizontal_animation.reset();
                    corner.vertical_animation.reset();
                }
            }
            Self::Rectangle(rectangle) => rectangle.reset(),
        }
    }

    fn constrain_to_viewport(&mut self, viewport: CursorViewport, target_geometry: CursorGeometry) {
        match self {
            Self::Trail(_) => {}
            Self::Rectangle(rectangle) => {
                rectangle.constrain_to_viewport(viewport, target_geometry);
            }
        }
    }

    fn update(&mut self, elapsed_seconds: f32, max_trail_distance: f32) -> bool {
        match self {
            Self::Trail(corners) => corners.iter_mut().fold(false, |active, corner| {
                corner.update(elapsed_seconds, max_trail_distance) || active
            }),
            Self::Rectangle(rectangle) => rectangle.update(elapsed_seconds),
        }
    }

    fn current_positions(&self) -> [AnimationPoint; 4] {
        match self {
            Self::Trail(corners) => corners.map(|corner| corner.current_position),
            Self::Rectangle(rectangle) => rectangle.corners(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct CursorAnimationState {
    geometry_animation: GeometryAnimation,
    target_geometry: Option<CursorGeometry>,
    last_logical_position: Option<LogicalCursorPosition>,
    last_viewport: Option<CursorViewport>,
    last_trail: Option<bool>,
    last_frame_at: Option<Instant>,
    active: bool,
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
        trail: bool,
        now: Instant,
    ) -> Option<[Point<Pixels>; 4]> {
        self.states.entry(selection_id).or_default().update(
            logical_position,
            target_bounds,
            viewport,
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
        let state = self.states.get(&selection_id)?;
        state.active.then(|| {
            animated_corners_bounds(
                &state
                    .current_positions()
                    .map(|position| point(px(position.x), px(position.y))),
            )
        })
    }
}

impl Default for CursorAnimationState {
    fn default() -> Self {
        Self {
            geometry_animation: GeometryAnimation::new_trail(),
            target_geometry: None,
            last_logical_position: None,
            last_viewport: None,
            last_trail: None,
            last_frame_at: None,
            active: false,
        }
    }
}

impl CursorAnimationState {
    pub(crate) fn update(
        &mut self,
        logical_position: LogicalCursorPosition,
        target_bounds: Bounds<Pixels>,
        viewport: CursorViewport,
        trail: bool,
        now: Instant,
    ) -> Option<[Point<Pixels>; 4]> {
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

        if self.active && self.last_trail != Some(trail) {
            self.snap(logical_position, target_geometry, viewport, trail, now);
            return None;
        }

        let logical_position_changed = self.last_logical_position != Some(logical_position);
        let viewport_changed = previous_viewport != viewport;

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
        self.last_trail = Some(trail);
        self.target_geometry = Some(target_geometry);

        if logical_position_changed && geometry_changed {
            let elapsed = if self.active {
                self.elapsed_since_last_frame(now)
            } else {
                Duration::ZERO
            };
            self.retarget(previous_geometry, target_geometry, viewport, trail);
            self.advance(elapsed, viewport);
            self.last_frame_at = Some(now);
        } else if self.active {
            if viewport_changed {
                self.geometry_animation
                    .constrain_to_viewport(viewport, target_geometry);
            }
            let elapsed = self.elapsed_since_last_frame(now);
            self.advance(elapsed, viewport);
            self.last_frame_at = Some(now);
        }

        self.active.then(|| {
            self.current_positions()
                .map(|position| point(px(position.x), px(position.y)))
        })
    }

    fn current_positions(&self) -> [AnimationPoint; 4] {
        self.geometry_animation.current_positions()
    }

    #[cfg(test)]
    fn trail_corners(&self) -> &[Corner; 4] {
        match &self.geometry_animation {
            GeometryAnimation::Trail(corners) => corners,
            GeometryAnimation::Rectangle(_) => panic!("expected trail animation state"),
        }
    }

    #[cfg(test)]
    fn rectangle_animation(&self) -> &RectangleAnimation {
        match &self.geometry_animation {
            GeometryAnimation::Rectangle(rectangle) => rectangle,
            GeometryAnimation::Trail(_) => panic!("expected rectangle animation state"),
        }
    }

    fn translate(&mut self, delta: AnimationPoint) {
        self.geometry_animation.translate(delta);
        if let Some(target_geometry) = &mut self.target_geometry {
            target_geometry.origin = target_geometry.origin + delta;
        }
    }

    pub(crate) fn reset(&mut self) {
        self.target_geometry = None;
        self.last_logical_position = None;
        self.last_viewport = None;
        self.last_trail = None;
        self.last_frame_at = None;
        self.active = false;
        self.geometry_animation.reset();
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
        self.last_trail = Some(trail);
        self.last_frame_at = Some(now);
        self.active = false;
    }

    fn retarget(
        &mut self,
        previous_geometry: CursorGeometry,
        geometry: CursorGeometry,
        viewport: CursorViewport,
        trail: bool,
    ) {
        self.active = if trail {
            if !matches!(self.geometry_animation, GeometryAnimation::Trail(_)) {
                self.geometry_animation = GeometryAnimation::snap_to(previous_geometry, true);
            }
            if let GeometryAnimation::Trail(corners) = &mut self.geometry_animation {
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
                corners.iter().any(|corner| {
                    corner.horizontal_animation.position != 0.0
                        || corner.vertical_animation.position != 0.0
                })
            } else {
                false
            }
        } else {
            if !matches!(self.geometry_animation, GeometryAnimation::Rectangle(_)) {
                self.geometry_animation = GeometryAnimation::snap_to(previous_geometry, false);
            }
            if let GeometryAnimation::Rectangle(rectangle) = &mut self.geometry_animation {
                rectangle.retarget(previous_geometry, geometry, viewport)
            } else {
                false
            }
        };
    }

    fn elapsed_since_last_frame(&self, now: Instant) -> Duration {
        self.last_frame_at
            .and_then(|last_frame_at| now.checked_duration_since(last_frame_at))
            .unwrap_or_default()
            .min(MAX_FRAME_DURATION)
    }

    fn advance(&mut self, elapsed: Duration, viewport: CursorViewport) {
        let elapsed_seconds = elapsed.as_secs_f32();
        let max_trail_distance = self
            .target_geometry
            .map(|geometry| geometry.width.max(geometry.height) * MAX_TRAIL_DISTANCE_FACTOR)
            .unwrap_or_default();
        self.active = self
            .geometry_animation
            .update(elapsed_seconds, max_trail_distance);

        if self.active
            && let Some(target_geometry) = self.target_geometry
        {
            self.geometry_animation
                .constrain_to_viewport(viewport, target_geometry);
            if let GeometryAnimation::Rectangle(rectangle) = &self.geometry_animation {
                self.active = rectangle.is_active();
            }
        }

        if !self.active
            && let Some(target_geometry) = self.target_geometry
        {
            self.geometry_animation.snap(target_geometry);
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

pub(crate) fn animated_corners_bounds(corners: &[Point<Pixels>; 4]) -> Bounds<Pixels> {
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

#[cfg(test)]
fn animated_corners_overlap_target(
    target_bounds: Bounds<Pixels>,
    corners: &[Point<Pixels>; 4],
) -> bool {
    animated_corners_bounds(corners).intersects(&target_bounds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::size;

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
        CursorViewport::new(
            point(px(0.0), px(0.0)),
            Bounds {
                origin: point(px(0.0), px(0.0)),
                size: size(px(800.0), px(600.0)),
            },
            Pixels::ZERO,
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
                trail,
                now + Duration::from_millis(frame * 16),
            );
        }

        assert!(!state.active);
        let target_geometry = CursorGeometry::from_bounds(target_bounds);
        assert_eq!(state.current_positions(), target_geometry.corners());
    }

    fn assert_axis_aligned_rect(
        corners: [Point<Pixels>; 4],
        expected_width: f32,
        expected_height: f32,
    ) {
        let top_left = corners[0];
        let top_right = corners[1];
        let bottom_right = corners[2];
        let bottom_left = corners[3];

        assert!((f32::from(top_left.x) - f32::from(bottom_left.x)).abs() <= GEOMETRY_EPSILON);
        assert!((f32::from(top_right.x) - f32::from(bottom_right.x)).abs() <= GEOMETRY_EPSILON);
        assert!((f32::from(top_left.y) - f32::from(top_right.y)).abs() <= GEOMETRY_EPSILON);
        assert!((f32::from(bottom_left.y) - f32::from(bottom_right.y)).abs() <= GEOMETRY_EPSILON);

        let width = f32::from(top_right.x) - f32::from(top_left.x);
        let height = f32::from(bottom_left.y) - f32::from(top_left.y);
        assert!(
            (width - expected_width).abs() <= GEOMETRY_EPSILON,
            "expected width {expected_width}, got {width}"
        );
        assert!(
            (height - expected_height).abs() <= GEOMETRY_EPSILON,
            "expected height {expected_height}, got {height}"
        );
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
            true,
            now,
        );
        state.update(
            logical_position(0, 10),
            bounds(100.0, 0.0),
            viewport(0.0),
            true,
            now,
        );
        state.update(
            logical_position(0, 10),
            bounds(100.0, 0.0),
            viewport(0.0),
            true,
            now + Duration::from_millis(16),
        );
        let position_before_retarget = state.current_positions();

        state.update(
            logical_position(0, 20),
            bounds(200.0, 0.0),
            viewport(0.0),
            true,
            now + Duration::from_millis(16),
        );
        assert_eq!(state.current_positions(), position_before_retarget);

        for frame in 2..30 {
            state.update(
                logical_position(0, 20),
                bounds(200.0, 0.0),
                viewport(0.0),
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
            true,
            now,
        );
        state.update(
            logical_position(0, 1),
            bounds(4.0, 0.0),
            viewport(0.0),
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
            true,
            now,
        );
        state.update(
            logical_position(0, 1),
            bounds(4.0, 0.0),
            viewport(0.0),
            true,
            now,
        );
        state.update(
            logical_position(0, 1),
            bounds(4.0, 0.0),
            viewport(0.0),
            true,
            now + Duration::from_millis(16),
        );
        let velocity_before_retarget = state.trail_corners()[0].horizontal_animation.velocity;
        assert_ne!(velocity_before_retarget, 0.0);

        state.update(
            logical_position(0, 2),
            bounds(8.0, 0.0),
            viewport(0.0),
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
            true,
            now,
        );

        let corners = state
            .update(
                logical_position(0, 1),
                bounds(4.0, 0.0),
                viewport(0.0),
                true,
                now + Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(corners[0].x, px(0.0));

        let corners = state
            .update(
                logical_position(0, 1),
                bounds(4.0, 0.0),
                viewport(0.0),
                true,
                now + Duration::from_secs(5) + Duration::from_millis(16),
            )
            .unwrap();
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
            true,
            now,
        );

        assert!(
            state
                .update(
                    logical_position(0, 1),
                    bounds_with_width(8.0, 0.0, 16.0),
                    viewport(0.0),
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
            true,
            now,
        );

        assert!(
            state
                .update(
                    logical_position(0, 1),
                    bounds_with_width(16.0, 0.0, 8.0),
                    viewport(0.0),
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
            true,
            now,
        );

        let corners = state
            .update(logical_position(0, 1), target, viewport(0.0), true, now)
            .unwrap();
        assert!(!animated_corners_overlap_target(target, &corners));

        let corners = state
            .update(
                logical_position(0, 1),
                target,
                viewport(0.0),
                true,
                now + Duration::from_millis(16),
            )
            .unwrap();
        assert!(animated_corners_overlap_target(target, &corners));

        let mut vertical_state = CursorAnimationState::default();
        let vertical_target = bounds_with_width(0.0, 20.0, 8.0);
        vertical_state.update(
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 8.0),
            viewport(0.0),
            true,
            now,
        );
        let corners = vertical_state
            .update(
                logical_position(1, 0),
                vertical_target,
                viewport(0.0),
                true,
                now,
            )
            .unwrap();
        assert!(!animated_corners_overlap_target(vertical_target, &corners));

        let corners = vertical_state
            .update(
                logical_position(1, 0),
                vertical_target,
                viewport(0.0),
                true,
                now + Duration::from_millis(16),
            )
            .unwrap();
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
            true,
            now,
        );

        assert!(
            state
                .update(
                    logical_position(0, 0),
                    bounds_with_width(4.0, 0.0, 16.0),
                    viewport(0.0),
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
            true,
            now,
        );
        state.update(
            logical_position(0, 20),
            bounds(100.0, 0.0),
            viewport(0.0),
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
            true,
            now,
        );
        state.update(
            logical_position(10, 25),
            bounds(200.0, 200.0),
            viewport(0.0),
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
            true,
            now,
        );

        assert!(
            state
                .update(
                    logical_position(1, 0),
                    bounds(0.0, 0.0),
                    viewport(1.0),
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
            true,
            now,
        );

        assert!(
            state
                .update(
                    logical_position(0, 0),
                    bounds(0.0, 0.0),
                    viewport(0.0),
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
            true,
            now,
        );
        state.update(
            logical_position(0, 10),
            bounds(100.0, 0.0),
            viewport(0.0),
            true,
            now,
        );
        state.update(
            logical_position(0, 10),
            bounds(100.0, 0.0),
            viewport(0.0),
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
                true,
                now,
            );
            state.update(
                logical_position(0, 10),
                bounds(100.0, 0.0),
                viewport(0.0),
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
                    true,
                    now,
                )
                .is_some()
        );
    }

    #[test]
    fn disabled_trail_preserves_cursor_size_during_long_horizontal_jump() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let target = bounds(200.0, 0.0);
        state.update(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            false,
            now,
        );

        let initial_corners = state
            .update(logical_position(0, 25), target, viewport(0.0), false, now)
            .unwrap();
        assert_axis_aligned_rect(initial_corners, 2.0, 20.0);
        assert!(
            (state.rectangle_animation().animation_length - ANIMATION_LENGTH_SECONDS).abs()
                < f32::EPSILON
        );

        let mut intermediate_frames = 0;
        let mut previous_x = 0.0;
        for frame in 1..30 {
            let Some(corners) = state.update(
                logical_position(0, 25),
                target,
                viewport(0.0),
                false,
                now + Duration::from_millis(frame * 16),
            ) else {
                break;
            };
            assert_axis_aligned_rect(corners, 2.0, 20.0);
            let current_x = f32::from(corners[0].x);
            assert!(current_x > previous_x);
            assert!(current_x < 200.0);
            previous_x = current_x;
            intermediate_frames += 1;
        }

        assert!(intermediate_frames >= 3);
        assert!(!state.active);
        assert_eq!(state.current_positions()[0].x, 200.0);
    }

    #[test]
    fn disabled_trail_preserves_cursor_size_during_diagonal_jump() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let target = bounds(200.0, 200.0);
        state.update(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            false,
            now,
        );

        let initial_corners = state
            .update(logical_position(10, 25), target, viewport(0.0), false, now)
            .unwrap();
        assert_axis_aligned_rect(initial_corners, 2.0, 20.0);

        let mut intermediate_frames = 0;
        for frame in 1..30 {
            let Some(corners) = state.update(
                logical_position(10, 25),
                target,
                viewport(0.0),
                false,
                now + Duration::from_millis(frame * 16),
            ) else {
                break;
            };
            assert_axis_aligned_rect(corners, 2.0, 20.0);
            assert!(f32::from(corners[0].x) > 0.0 && f32::from(corners[0].x) < 200.0);
            assert!(f32::from(corners[0].y) > 0.0 && f32::from(corners[0].y) < 200.0);
            intermediate_frames += 1;
        }

        assert!(intermediate_frames >= 3);
        assert!(!state.active);
        assert_eq!(state.current_positions()[0].x, 200.0);
        assert_eq!(state.current_positions()[0].y, 200.0);
    }

    #[test]
    fn disabled_trail_short_movement_uses_short_duration_and_preserves_momentum() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            false,
            now,
        );
        state.update(
            logical_position(0, 1),
            bounds(4.0, 0.0),
            viewport(0.0),
            false,
            now,
        );

        assert!(
            (state.rectangle_animation().animation_length - SHORT_ANIMATION_LENGTH_SECONDS).abs()
                < f32::EPSILON
        );

        let corners = state
            .update(
                logical_position(0, 1),
                bounds(4.0, 0.0),
                viewport(0.0),
                false,
                now + Duration::from_millis(16),
            )
            .unwrap();
        assert_axis_aligned_rect(corners, 2.0, 20.0);
        let velocity_before_retarget = state.rectangle_animation().horizontal_animation.velocity;
        assert_ne!(velocity_before_retarget, 0.0);

        let corners = state
            .update(
                logical_position(0, 2),
                bounds(8.0, 0.0),
                viewport(0.0),
                false,
                now + Duration::from_millis(16),
            )
            .unwrap();
        assert_axis_aligned_rect(corners, 2.0, 20.0);
        assert_eq!(
            state.rectangle_animation().horizontal_animation.velocity,
            velocity_before_retarget
        );

        assert_converges_to(
            &mut state,
            logical_position(0, 2),
            bounds(8.0, 0.0),
            viewport(0.0),
            false,
            now + Duration::from_millis(16),
        );
    }

    #[test]
    fn disabled_trail_width_change_interpolates_without_skew() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let target = bounds_with_width(160.0, 40.0, 16.0);
        state.update(
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 8.0),
            viewport(0.0),
            false,
            now,
        );
        state.update(logical_position(2, 20), target, viewport(0.0), false, now);

        for frame in 1..30 {
            let Some(corners) = state.update(
                logical_position(2, 20),
                target,
                viewport(0.0),
                false,
                now + Duration::from_millis(frame * 16),
            ) else {
                break;
            };
            assert!((f32::from(corners[0].x) - f32::from(corners[3].x)).abs() <= GEOMETRY_EPSILON);
            assert!((f32::from(corners[1].x) - f32::from(corners[2].x)).abs() <= GEOMETRY_EPSILON);
            assert!((f32::from(corners[0].y) - f32::from(corners[1].y)).abs() <= GEOMETRY_EPSILON);
            assert!((f32::from(corners[3].y) - f32::from(corners[2].y)).abs() <= GEOMETRY_EPSILON);
            let width = f32::from(corners[1].x) - f32::from(corners[0].x);
            assert!(width >= 8.0 - GEOMETRY_EPSILON && width <= 16.0 + GEOMETRY_EPSILON);
        }

        assert!(!state.active);
        assert_eq!(state.current_positions()[0].x, 160.0);
        assert_eq!(state.current_positions()[1].x, 176.0);
    }

    #[test]
    fn disabled_trail_horizontal_width_change_uses_shared_duration_without_inverting() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let target = bounds_with_width(128.0, 0.0, 16.0);
        state.update(
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 8.0),
            viewport(0.0),
            false,
            now,
        );
        state.update(logical_position(0, 16), target, viewport(0.0), false, now);

        assert!(
            (state.rectangle_animation().animation_length - ANIMATION_LENGTH_SECONDS).abs()
                < f32::EPSILON,
            "expected duration {ANIMATION_LENGTH_SECONDS}, got {}",
            state.rectangle_animation().animation_length
        );

        for frame in 1..30 {
            let Some(corners) = state.update(
                logical_position(0, 16),
                target,
                viewport(0.0),
                false,
                now + Duration::from_millis(frame * 16),
            ) else {
                break;
            };
            assert!((f32::from(corners[0].x) - f32::from(corners[3].x)).abs() <= GEOMETRY_EPSILON);
            assert!((f32::from(corners[1].x) - f32::from(corners[2].x)).abs() <= GEOMETRY_EPSILON);
            assert!((f32::from(corners[0].y) - f32::from(corners[1].y)).abs() <= GEOMETRY_EPSILON);
            assert!((f32::from(corners[3].y) - f32::from(corners[2].y)).abs() <= GEOMETRY_EPSILON);
            let width = f32::from(corners[1].x) - f32::from(corners[0].x);
            assert!(
                width >= 8.0 - GEOMETRY_EPSILON && width <= 16.0 + GEOMETRY_EPSILON,
                "cursor width inverted or stretched on frame {frame}: {width}"
            );
        }

        assert!(!state.active);
        assert_eq!(state.current_positions()[0].x, 128.0);
        assert_eq!(state.current_positions()[1].x, 144.0);

        let mut short_state = CursorAnimationState::default();
        let short_target = bounds_with_width(16.0, 0.0, 16.0);
        short_state.update(
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 8.0),
            viewport(0.0),
            false,
            now,
        );
        short_state.update(
            logical_position(0, 2),
            short_target,
            viewport(0.0),
            false,
            now,
        );
        assert!(
            (short_state.rectangle_animation().animation_length - SHORT_ANIMATION_LENGTH_SECONDS)
                .abs()
                < f32::EPSILON
        );
        for frame in 1..30 {
            let Some(corners) = short_state.update(
                logical_position(0, 2),
                short_target,
                viewport(0.0),
                false,
                now + Duration::from_millis(frame * 16),
            ) else {
                break;
            };
            let width = f32::from(corners[1].x) - f32::from(corners[0].x);
            assert!(width >= 8.0 - GEOMETRY_EPSILON && width <= 16.0 + GEOMETRY_EPSILON);
        }
        assert!(!short_state.active);
    }

    #[test]
    fn toggling_trail_mid_animation_snaps_to_avoid_skew() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let target = bounds(200.0, 0.0);
        state.update(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            true,
            now,
        );
        state.update(logical_position(0, 25), target, viewport(0.0), true, now);
        let stretched = state
            .update(
                logical_position(0, 25),
                target,
                viewport(0.0),
                true,
                now + Duration::from_millis(16),
            )
            .unwrap();
        assert!(f32::from(stretched[1].x) - f32::from(stretched[0].x) > 10.0);

        assert!(
            state
                .update(
                    logical_position(0, 25),
                    target,
                    viewport(0.0),
                    false,
                    now + Duration::from_millis(32),
                )
                .is_none()
        );
        assert!(!state.active);
        assert_eq!(state.current_positions()[0].x, 200.0);
        assert_eq!(state.current_positions()[1].x, 202.0);

        let next_target = bounds(0.0, 0.0);
        state.update(
            logical_position(0, 0),
            next_target,
            viewport(0.0),
            false,
            now + Duration::from_millis(48),
        );
        let rigid = state
            .update(
                logical_position(0, 0),
                next_target,
                viewport(0.0),
                false,
                now + Duration::from_millis(64),
            )
            .unwrap();
        assert_axis_aligned_rect(rigid, 2.0, 20.0);
    }

    #[test]
    fn disabled_trail_repeated_page_down_keeps_cursor_in_viewport() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let target = bounds(0.0, 520.0);

        state.update(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            false,
            now,
        );

        let mut current_time = now;
        let mut last_row = 0;
        let mut last_scroll_y = 0.0;

        for step in 1..=20 {
            last_row = step * 30;
            last_scroll_y = (last_row - 26) as f64;
            let current_viewport = viewport(last_scroll_y);

            for frame_offset_ms in [0, 16] {
                let frame_time = current_time + Duration::from_millis(frame_offset_ms);
                if let Some(corners) = state.update(
                    logical_position(last_row, 0),
                    target,
                    current_viewport,
                    false,
                    frame_time,
                ) {
                    assert_axis_aligned_rect(corners, 2.0, 20.0);
                    let animated_bounds = animated_corners_bounds(&corners);
                    assert!(
                        f32::from(animated_bounds.top()) >= -GEOMETRY_EPSILON
                            && f32::from(animated_bounds.bottom()) <= 600.0 + GEOMETRY_EPSILON,
                        "cursor left viewport on Page Down step {step} (+{frame_offset_ms}ms): {:?}",
                        animated_bounds
                    );
                }
            }

            current_time += Duration::from_millis(32);
        }

        assert_converges_to(
            &mut state,
            logical_position(last_row, 0),
            target,
            viewport(last_scroll_y),
            false,
            current_time - Duration::from_millis(16),
        );
    }

    #[test]
    fn disabled_trail_repeated_page_up_keeps_cursor_in_viewport() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let target = bounds(0.0, 60.0);

        state.update(
            logical_position(600, 0),
            target,
            viewport(597.0),
            false,
            now,
        );

        let mut current_time = now;
        let mut last_row = 600;
        let mut last_scroll_y = 597.0;

        for step in 1..=20 {
            last_row = 600 - step * 30;
            last_scroll_y = (last_row as f64 - 3.0).max(0.0);
            let current_viewport = viewport(last_scroll_y);
            let step_target = bounds(0.0, ((last_row as f64 - last_scroll_y) * 20.0) as f32);

            for frame_offset_ms in [0, 16] {
                let frame_time = current_time + Duration::from_millis(frame_offset_ms);
                if let Some(corners) = state.update(
                    logical_position(last_row, 0),
                    step_target,
                    current_viewport,
                    false,
                    frame_time,
                ) {
                    assert_axis_aligned_rect(corners, 2.0, 20.0);
                    let animated_bounds = animated_corners_bounds(&corners);
                    assert!(
                        f32::from(animated_bounds.top()) >= -GEOMETRY_EPSILON
                            && f32::from(animated_bounds.bottom()) <= 600.0 + GEOMETRY_EPSILON,
                        "cursor left viewport on Page Up step {step} (+{frame_offset_ms}ms): {:?}",
                        animated_bounds
                    );
                }
            }

            current_time += Duration::from_millis(32);
        }

        let final_target = bounds(0.0, ((last_row as f64 - last_scroll_y) * 20.0) as f32);
        assert_converges_to(
            &mut state,
            logical_position(last_row, 0),
            final_target,
            viewport(last_scroll_y),
            false,
            current_time - Duration::from_millis(16),
        );
    }

    #[test]
    fn disabled_trail_long_jump_during_active_animation_does_not_overshoot() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let jump_target = bounds(0.0, 520.0);
        let jump_viewport = viewport(974.0);

        state.update(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            false,
            now,
        );
        state.update(
            logical_position(1, 0),
            bounds(0.0, 20.0),
            viewport(0.0),
            false,
            now,
        );

        let jump_time = now + Duration::from_millis(16);
        let corners = state
            .update(
                logical_position(1000, 0),
                jump_target,
                jump_viewport,
                false,
                jump_time,
            )
            .unwrap();
        assert_axis_aligned_rect(corners, 2.0, 20.0);
        assert!(
            f32::from(corners[0].y) >= -GEOMETRY_EPSILON
                && f32::from(corners[0].y) <= 520.0 + GEOMETRY_EPSILON,
            "cursor out of range on jump frame: {}",
            f32::from(corners[0].y)
        );

        for frame in 1..30 {
            let Some(corners) = state.update(
                logical_position(1000, 0),
                jump_target,
                jump_viewport,
                false,
                jump_time + Duration::from_millis(frame * 16),
            ) else {
                break;
            };
            assert_axis_aligned_rect(corners, 2.0, 20.0);
            let y = f32::from(corners[0].y);
            assert!(
                y >= -GEOMETRY_EPSILON && y <= 520.0 + GEOMETRY_EPSILON,
                "cursor overshot or left viewport on frame {frame} (+{}ms): y = {y}",
                frame * 16
            );
        }

        assert!(!state.active);
        assert_eq!(state.current_positions()[0].y, 520.0);
    }

    #[test]
    fn disabled_trail_horizontal_autoscroll_clamps_to_viewport_with_nonzero_origin() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let make_viewport = |scroll_x: f64| {
            CursorViewport::new(
                point(px(64.0), px(40.0)),
                Bounds {
                    origin: point(px(60.0), px(40.0)),
                    size: size(px(800.0), px(600.0)),
                },
                Pixels::ZERO,
                point(scroll_x, 0.0),
                point(scroll_x * 8.0, 0.0),
                px(20.0),
                px(8.0),
            )
        };

        state.update(
            logical_position(0, 0),
            bounds(64.0, 40.0),
            make_viewport(0.0),
            false,
            now,
        );

        let target = bounds(464.0, 40.0);
        let scrolled_viewport = make_viewport(250.0);
        let initial_corners = state
            .update(
                logical_position(0, 300),
                target,
                scrolled_viewport,
                false,
                now,
            )
            .unwrap();
        assert_axis_aligned_rect(initial_corners, 2.0, 20.0);
        assert!((f32::from(initial_corners[0].x) - 60.0).abs() <= GEOMETRY_EPSILON);
        assert!((f32::from(initial_corners[0].y) - 40.0).abs() <= GEOMETRY_EPSILON);

        for frame in 1..30 {
            let Some(corners) = state.update(
                logical_position(0, 300),
                target,
                scrolled_viewport,
                false,
                now + Duration::from_millis(frame * 16),
            ) else {
                break;
            };
            assert_axis_aligned_rect(corners, 2.0, 20.0);
            let animated_bounds = animated_corners_bounds(&corners);
            assert!(
                f32::from(animated_bounds.left()) >= 60.0 - GEOMETRY_EPSILON
                    && f32::from(animated_bounds.right()) <= 860.0 + GEOMETRY_EPSILON
            );
        }

        assert!(!state.active);
        assert_eq!(state.current_positions()[0].x, 464.0);
    }

    #[test]
    fn disabled_trail_horizontal_move_on_partially_visible_row_does_not_shift_vertically() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let target = bounds(100.0, 590.0);

        state.update(
            logical_position(29, 0),
            bounds(0.0, 590.0),
            viewport(0.5),
            false,
            now,
        );

        let initial_corners = state
            .update(logical_position(29, 12), target, viewport(0.5), false, now)
            .unwrap();
        assert_axis_aligned_rect(initial_corners, 2.0, 20.0);
        assert!((f32::from(initial_corners[0].y) - 590.0).abs() <= GEOMETRY_EPSILON);

        for frame in 1..30 {
            let Some(corners) = state.update(
                logical_position(29, 12),
                target,
                viewport(0.5),
                false,
                now + Duration::from_millis(frame * 16),
            ) else {
                break;
            };
            assert_axis_aligned_rect(corners, 2.0, 20.0);
            assert!(
                (f32::from(corners[0].y) - 590.0).abs() <= GEOMETRY_EPSILON,
                "unexpected vertical shift on frame {frame}: y = {}",
                f32::from(corners[0].y)
            );
        }

        assert!(!state.active);
        assert_eq!(state.current_positions()[0].x, 100.0);
        assert_eq!(state.current_positions()[0].y, 590.0);
    }

    #[test]
    fn disabled_trail_mid_animation_direction_and_width_change_does_not_invert() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let first_target = bounds_with_width(96.0, 0.0, 16.0);
        let second_target = bounds_with_width(40.0, 0.0, 8.0);

        state.update(
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 8.0),
            viewport(0.0),
            false,
            now,
        );
        state.update(
            logical_position(0, 12),
            first_target,
            viewport(0.0),
            false,
            now,
        );

        let retarget_time = now + Duration::from_micros(16_655);
        state.update(
            logical_position(0, 12),
            first_target,
            viewport(0.0),
            false,
            retarget_time,
        );

        let retarget_corners = state
            .update(
                logical_position(0, 5),
                second_target,
                viewport(0.0),
                false,
                retarget_time,
            )
            .unwrap();
        let retarget_width = f32::from(retarget_corners[1].x) - f32::from(retarget_corners[0].x);
        assert!(
            retarget_width >= 8.0 - GEOMETRY_EPSILON && retarget_width <= 16.0 + GEOMETRY_EPSILON,
            "unexpected cursor width at retarget: {retarget_width}"
        );

        for frame in 1..30 {
            let Some(corners) = state.update(
                logical_position(0, 5),
                second_target,
                viewport(0.0),
                false,
                retarget_time + Duration::from_millis(frame * 16),
            ) else {
                break;
            };
            assert!((f32::from(corners[0].x) - f32::from(corners[3].x)).abs() <= GEOMETRY_EPSILON);
            assert!((f32::from(corners[1].x) - f32::from(corners[2].x)).abs() <= GEOMETRY_EPSILON);
            assert!((f32::from(corners[0].y) - f32::from(corners[1].y)).abs() <= GEOMETRY_EPSILON);
            assert!((f32::from(corners[3].y) - f32::from(corners[2].y)).abs() <= GEOMETRY_EPSILON);
            let width = f32::from(corners[1].x) - f32::from(corners[0].x);
            assert!(
                width >= 8.0 - GEOMETRY_EPSILON && width <= 16.0 + GEOMETRY_EPSILON,
                "cursor width inverted or out of bounds on frame {frame}: left={}, right={}, width={width}",
                f32::from(corners[0].x),
                f32::from(corners[1].x),
            );
        }

        assert!(!state.active);
        assert_eq!(state.current_positions()[0].x, 40.0);
        assert_eq!(state.current_positions()[1].x, 48.0);
    }

    #[test]
    fn disabled_trail_shrinking_from_wide_cursor_and_retargeting_never_inverts() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let first_target = bounds_with_width(32.0, 0.0, 8.0);
        let second_target = bounds_with_width(40.0, 0.0, 16.0);

        state.update(
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 32.0),
            viewport(0.0),
            false,
            now,
        );
        state.update(
            logical_position(0, 1),
            first_target,
            viewport(0.0),
            false,
            now,
        );

        for frame in 1..=2 {
            state.update(
                logical_position(0, 1),
                first_target,
                viewport(0.0),
                false,
                now + Duration::from_millis(frame * 16),
            );
        }

        let retarget_time = now + Duration::from_millis(32);
        let retarget_corners = state
            .update(
                logical_position(0, 2),
                second_target,
                viewport(0.0),
                false,
                retarget_time,
            )
            .expect("retarget should remain active");
        let retarget_width = f32::from(retarget_corners[1].x) - f32::from(retarget_corners[0].x);
        assert_axis_aligned_rect(retarget_corners, retarget_width, 20.0);
        assert!(
            retarget_width > 8.0 && retarget_width < 16.0,
            "unexpected width at retarget: {retarget_width}"
        );

        for frame in 1..30 {
            let Some(corners) = state.update(
                logical_position(0, 2),
                second_target,
                viewport(0.0),
                false,
                retarget_time + Duration::from_millis(frame * 16),
            ) else {
                break;
            };
            let width = f32::from(corners[1].x) - f32::from(corners[0].x);
            assert_axis_aligned_rect(corners, width, 20.0);
            assert!(
                width >= retarget_width - GEOMETRY_EPSILON && width <= 16.0 + GEOMETRY_EPSILON,
                "cursor width regressed or overshot target on frame {frame}: {width} (retarget={retarget_width})"
            );
        }

        assert!(!state.active);
        assert_eq!(
            state.current_positions(),
            CursorGeometry::from_bounds(second_target).corners()
        );
    }

    #[test]
    fn toggling_trail_while_idle_animates_with_new_mode() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let first_target = bounds(200.0, 0.0);

        state.update(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            true,
            now,
        );
        assert!(!state.active);

        state.update(
            logical_position(0, 25),
            first_target,
            viewport(0.0),
            false,
            now,
        );
        let rigid = state
            .update(
                logical_position(0, 25),
                first_target,
                viewport(0.0),
                false,
                now + Duration::from_millis(16),
            )
            .unwrap();
        assert_axis_aligned_rect(rigid, 2.0, 20.0);

        assert_converges_to(
            &mut state,
            logical_position(0, 25),
            first_target,
            viewport(0.0),
            false,
            now + Duration::from_millis(16),
        );

        let settle_time = now + Duration::from_millis(30 * 16);
        let second_target = bounds(0.0, 0.0);
        state.update(
            logical_position(0, 0),
            second_target,
            viewport(0.0),
            true,
            settle_time,
        );
        let stretched = state
            .update(
                logical_position(0, 0),
                second_target,
                viewport(0.0),
                true,
                settle_time + Duration::from_millis(16),
            )
            .unwrap();
        assert!(f32::from(stretched[1].x) - f32::from(stretched[0].x) > 10.0);
    }

    #[test]
    fn disabled_trail_repeated_page_down_with_sticky_headers_stays_below_sticky_headers() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let sticky_header_height = px(60.0);
        let make_viewport = |scroll_y: f64, sticky_height: Pixels| {
            CursorViewport::new(
                point(px(0.0), px(0.0)),
                Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(800.0), px(200.0)),
                },
                sticky_height,
                point(0.0, scroll_y),
                point(0.0, scroll_y * 20.0),
                px(20.0),
                px(8.0),
            )
        };
        let target = bounds(0.0, 120.0);

        state.update(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            make_viewport(0.0, Pixels::ZERO),
            false,
            now,
        );

        let mut current_time = now;
        let mut last_row = 0;
        let mut last_scroll_y = 0.0;

        for step in 1..=20 {
            last_row = step * 10;
            last_scroll_y = (last_row - 6) as f64;
            let current_viewport = make_viewport(last_scroll_y, sticky_header_height);

            for frame_offset_ms in [0, 16] {
                let frame_time = current_time + Duration::from_millis(frame_offset_ms);
                if let Some(corners) = state.update(
                    logical_position(last_row, 0),
                    target,
                    current_viewport,
                    false,
                    frame_time,
                ) {
                    assert_axis_aligned_rect(corners, 2.0, 20.0);
                    let animated_bounds = animated_corners_bounds(&corners);
                    assert!(
                        f32::from(animated_bounds.top()) >= 60.0 - GEOMETRY_EPSILON
                            && f32::from(animated_bounds.bottom()) <= 200.0 + GEOMETRY_EPSILON,
                        "cursor entered sticky headers or left viewport on Page Down step {step} (+{frame_offset_ms}ms): {:?}",
                        animated_bounds
                    );
                }
            }

            current_time += Duration::from_millis(32);
        }

        assert_converges_to(
            &mut state,
            logical_position(last_row, 0),
            target,
            make_viewport(last_scroll_y, sticky_header_height),
            false,
            current_time - Duration::from_millis(16),
        );
    }

    #[test]
    fn disabled_trail_sticky_header_height_change_on_scroll_does_not_snap() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let make_viewport = |scroll_y: f64, sticky_height: Pixels| {
            CursorViewport::new(
                point(px(0.0), px(0.0)),
                Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(800.0), px(200.0)),
                },
                sticky_height,
                point(0.0, scroll_y),
                point(0.0, scroll_y * 20.0),
                px(20.0),
                px(8.0),
            )
        };

        state.update(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            make_viewport(0.0, Pixels::ZERO),
            false,
            now,
        );

        let target = bounds(0.0, 120.0);
        let initial = state
            .update(
                logical_position(20, 0),
                target,
                make_viewport(14.0, px(60.0)),
                false,
                now,
            )
            .expect("entering sticky headers on scroll should animate");
        assert!(state.active);
        assert!((f32::from(initial[0].y) - 60.0).abs() <= GEOMETRY_EPSILON);

        let slid = state
            .update(
                logical_position(20, 0),
                bounds(0.0, 110.0),
                make_viewport(14.5, px(40.0)),
                false,
                now + Duration::from_millis(16),
            )
            .expect("sliding sticky header on scroll should not snap active animation");
        assert!(state.active);
        assert!(f32::from(slid[0].y) > 40.0);
    }

    #[test]
    fn disabled_trail_long_in_viewport_jump_does_not_clamp_to_max_trail_distance() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let wide_viewport = CursorViewport::new(
            point(px(0.0), px(0.0)),
            Bounds {
                origin: point(px(0.0), px(0.0)),
                size: size(px(2560.0), px(600.0)),
            },
            Pixels::ZERO,
            point(0.0, 0.0),
            point(0.0, 0.0),
            px(20.0),
            px(8.0),
        );
        let target = bounds(2404.0, 0.0);

        state.update(
            logical_position(0, 0),
            bounds(4.0, 0.0),
            wide_viewport,
            false,
            now,
        );

        let initial = state
            .update(logical_position(0, 300), target, wide_viewport, false, now)
            .expect("long jump inside wide viewport should animate");
        assert_axis_aligned_rect(initial, 2.0, 20.0);
        assert!(
            (f32::from(initial[0].x) - 4.0).abs() <= GEOMETRY_EPSILON,
            "cursor should start at x=4.0 without trail distance clamp, got {}",
            f32::from(initial[0].x)
        );

        assert_converges_to(
            &mut state,
            logical_position(0, 300),
            target,
            wide_viewport,
            false,
            now,
        );
    }

    #[test]
    fn disabled_trail_long_in_viewport_retarget_does_not_overshoot_viewport() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let wide_viewport = CursorViewport::new(
            point(px(0.0), px(0.0)),
            Bounds {
                origin: point(px(0.0), px(0.0)),
                size: size(px(3800.0), px(600.0)),
            },
            Pixels::ZERO,
            point(0.0, 0.0),
            point(0.0, 0.0),
            px(8.0),
            px(8.0),
        );
        let bar = |x: f32| Bounds {
            origin: point(px(x), px(0.0)),
            size: size(px(2.0), px(8.0)),
        };

        state.update(logical_position(0, 0), bar(4.0), wide_viewport, false, now);
        state.update(logical_position(0, 1), bar(9.0), wide_viewport, false, now);

        let retarget_time = now + Duration::from_millis(32);
        let target = bar(3764.0);
        let at_retarget = state
            .update(
                logical_position(0, 470),
                target,
                wide_viewport,
                false,
                retarget_time,
            )
            .expect("long retarget inside wide viewport should animate");
        assert_axis_aligned_rect(at_retarget, 2.0, 8.0);
        assert!(
            f32::from(at_retarget[0].x) >= 4.0 - GEOMETRY_EPSILON
                && f32::from(at_retarget[1].x) <= 3766.0 + GEOMETRY_EPSILON,
            "unexpected position at retarget: {:?}",
            at_retarget
        );

        for frame in 1..30 {
            let Some(corners) = state.update(
                logical_position(0, 470),
                target,
                wide_viewport,
                false,
                retarget_time + Duration::from_millis(frame * 16),
            ) else {
                break;
            };
            assert_axis_aligned_rect(corners, 2.0, 8.0);
            assert!(
                f32::from(corners[0].x) >= 4.0 - GEOMETRY_EPSILON
                    && f32::from(corners[1].x) <= 3766.0 + GEOMETRY_EPSILON,
                "cursor overshot target or left viewport on frame {frame}: left={}, right={}",
                f32::from(corners[0].x),
                f32::from(corners[1].x)
            );
        }

        assert!(!state.active);
        assert_eq!(state.current_positions()[0].x, 3764.0);
    }

    #[test]
    fn disabled_trail_scroll_only_during_animation_constrains_to_viewport() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();

        state.update(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            false,
            now,
        );

        let page_down_target = bounds(0.0, 520.0);
        state.update(
            logical_position(29, 0),
            page_down_target,
            viewport(3.0),
            false,
            now,
        );
        for frame in 1..=3 {
            state.update(
                logical_position(29, 0),
                page_down_target,
                viewport(3.0),
                false,
                now + Duration::from_millis(frame * 16),
            );
        }
        assert!(state.active);

        let scroll_top_time = now + Duration::from_millis(48);
        let scroll_top_target = bounds(0.0, 60.0);
        if let Some(corners) = state.update(
            logical_position(29, 0),
            scroll_top_target,
            viewport(26.0),
            false,
            scroll_top_time,
        ) {
            assert_axis_aligned_rect(corners, 2.0, 20.0);
            let animated_bounds = animated_corners_bounds(&corners);
            assert!(
                f32::from(animated_bounds.top()) >= -GEOMETRY_EPSILON
                    && f32::from(animated_bounds.bottom()) <= 600.0 + GEOMETRY_EPSILON,
                "cursor left viewport immediately after scroll-only update: {:?}",
                animated_bounds
            );
        }

        for frame in 1..30 {
            let Some(corners) = state.update(
                logical_position(29, 0),
                scroll_top_target,
                viewport(26.0),
                false,
                scroll_top_time + Duration::from_millis(frame * 16),
            ) else {
                break;
            };
            assert_axis_aligned_rect(corners, 2.0, 20.0);
            let animated_bounds = animated_corners_bounds(&corners);
            assert!(
                f32::from(animated_bounds.top()) >= -GEOMETRY_EPSILON
                    && f32::from(animated_bounds.bottom()) <= 600.0 + GEOMETRY_EPSILON,
                "cursor left viewport on frame {frame} (+{}ms) after scroll-only update: {:?}",
                frame * 16,
                animated_bounds
            );
        }

        assert!(!state.active);
        assert_eq!(state.current_positions()[0].y, 60.0);
    }

    #[test]
    fn disabled_trail_scroll_only_constraint_preserves_velocity_on_unaffected_axis() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();

        state.update(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            false,
            now,
        );

        let diagonal_target = bounds(200.0, 520.0);
        state.update(
            logical_position(29, 25),
            diagonal_target,
            viewport(3.0),
            false,
            now,
        );
        for frame in 1..=3 {
            state.update(
                logical_position(29, 25),
                diagonal_target,
                viewport(3.0),
                false,
                now + Duration::from_millis(frame * 16),
            );
        }
        let horizontal_velocity_before_scroll =
            state.rectangle_animation().horizontal_animation.velocity;
        let vertical_velocity_before_scroll =
            state.rectangle_animation().vertical_animation.velocity;
        assert_ne!(horizontal_velocity_before_scroll, 0.0);
        assert_ne!(vertical_velocity_before_scroll, 0.0);

        let scroll_top_time = now + Duration::from_millis(48);
        let corners = state
            .update(
                logical_position(29, 25),
                bounds(200.0, 60.0),
                viewport(26.0),
                false,
                scroll_top_time,
            )
            .expect("diagonal animation should remain active after vertical scroll");
        assert!(f32::from(corners[0].y) >= -GEOMETRY_EPSILON);
        assert_eq!(
            state.rectangle_animation().horizontal_animation.velocity,
            horizontal_velocity_before_scroll
        );
        assert_eq!(state.rectangle_animation().vertical_animation.velocity, 0.0);
    }

    #[test]
    fn disabled_trail_scroll_only_post_advance_constrains_surviving_velocity() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let cell_width = 8.5_f32;
        let content_origin_x = 2.98_f32;
        let horizontal_viewport = |scroll_px_x: f64| {
            CursorViewport::new(
                point(px(content_origin_x), px(0.0)),
                Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(800.0), px(600.0)),
                },
                Pixels::ZERO,
                point(scroll_px_x / f64::from(cell_width), 0.0),
                point(scroll_px_x, 0.0),
                px(20.0),
                px(cell_width),
            )
        };
        let block = |column: u32, scroll_px_x: f64| {
            bounds_with_width(
                content_origin_x + column as f32 * cell_width - scroll_px_x as f32,
                0.0,
                cell_width,
            )
        };

        state.update(
            logical_position(0, 14),
            block(14, 0.0),
            horizontal_viewport(0.0),
            false,
            now,
        );
        state.update(
            logical_position(0, 7),
            block(7, 0.0),
            horizontal_viewport(0.0),
            false,
            now,
        );
        state.update(
            logical_position(0, 0),
            block(0, 0.0),
            horizontal_viewport(0.0),
            false,
            now + Duration::from_millis(16),
        );
        state.update(
            logical_position(0, 8),
            block(8, 0.0),
            horizontal_viewport(0.0),
            false,
            now + Duration::from_millis(18),
        );

        let scroll_time = now + Duration::from_millis(34);
        let scrolled_target = block(8, 70.0);
        let scrolled_viewport = horizontal_viewport(70.0);
        let corners = state
            .update(
                logical_position(0, 8),
                scrolled_target,
                scrolled_viewport,
                false,
                scroll_time,
            )
            .expect("animation should stay active after horizontal scroll");
        assert_axis_aligned_rect(corners, cell_width, 20.0);
        let animated_bounds = animated_corners_bounds(&corners);
        assert!(
            f32::from(animated_bounds.left()) >= -GEOMETRY_EPSILON
                && f32::from(animated_bounds.right()) <= 800.0 + GEOMETRY_EPSILON,
            "cursor left viewport after advancing surviving velocity on scroll-only frame: {:?}",
            animated_bounds
        );
        assert_eq!(
            state.rectangle_animation().horizontal_animation.velocity,
            0.0
        );

        for frame in 1..30 {
            let Some(corners) = state.update(
                logical_position(0, 8),
                scrolled_target,
                scrolled_viewport,
                false,
                scroll_time + Duration::from_millis(frame * 16),
            ) else {
                break;
            };
            assert_axis_aligned_rect(corners, cell_width, 20.0);
            let animated_bounds = animated_corners_bounds(&corners);
            assert!(
                f32::from(animated_bounds.left()) >= -GEOMETRY_EPSILON
                    && f32::from(animated_bounds.right()) <= 800.0 + GEOMETRY_EPSILON,
                "cursor left viewport on frame {frame}: {:?}",
                animated_bounds
            );
        }

        assert!(!state.active);
        assert!(
            (state.current_positions()[0].x - f32::from(scrolled_target.origin.x)).abs()
                <= GEOMETRY_EPSILON
        );
    }

    #[test]
    fn disabled_trail_post_advance_constraint_preserves_velocity_on_unaffected_axis() {
        let now = Instant::now();
        let mut scrolled_state = CursorAnimationState::default();
        let mut unscrolled_state = CursorAnimationState::default();
        let cell_width = 8.5_f32;
        let content_origin_x = 2.98_f32;
        let horizontal_viewport = |scroll_px_x: f64| {
            CursorViewport::new(
                point(px(content_origin_x), px(0.0)),
                Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(800.0), px(600.0)),
                },
                Pixels::ZERO,
                point(scroll_px_x / f64::from(cell_width), 0.0),
                point(scroll_px_x, 0.0),
                px(20.0),
                px(cell_width),
            )
        };
        let block = |row: u32, column: u32, scroll_px_x: f64| {
            bounds_with_width(
                content_origin_x + column as f32 * cell_width - scroll_px_x as f32,
                row as f32 * 20.0,
                cell_width,
            )
        };

        for state in [&mut scrolled_state, &mut unscrolled_state] {
            state.update(
                logical_position(0, 14),
                block(0, 14, 0.0),
                horizontal_viewport(0.0),
                false,
                now,
            );
            state.update(
                logical_position(10, 14),
                block(10, 14, 0.0),
                horizontal_viewport(0.0),
                false,
                now,
            );
            state.update(
                logical_position(10, 7),
                block(10, 7, 0.0),
                horizontal_viewport(0.0),
                false,
                now,
            );
            state.update(
                logical_position(10, 0),
                block(10, 0, 0.0),
                horizontal_viewport(0.0),
                false,
                now + Duration::from_millis(16),
            );
            state.update(
                logical_position(10, 8),
                block(10, 8, 0.0),
                horizontal_viewport(0.0),
                false,
                now + Duration::from_millis(18),
            );
        }

        let scroll_time = now + Duration::from_millis(34);
        unscrolled_state
            .update(
                logical_position(10, 8),
                block(10, 8, 0.0),
                horizontal_viewport(0.0),
                false,
                scroll_time,
            )
            .expect("unscrolled animation should remain active");
        let corners = scrolled_state
            .update(
                logical_position(10, 8),
                block(10, 8, 70.0),
                horizontal_viewport(70.0),
                false,
                scroll_time,
            )
            .expect("scrolled animation should remain active");

        let animated_bounds = animated_corners_bounds(&corners);
        assert!(f32::from(animated_bounds.left()) >= -GEOMETRY_EPSILON);
        assert_eq!(
            scrolled_state
                .rectangle_animation()
                .horizontal_animation
                .velocity,
            0.0
        );
        assert_ne!(
            unscrolled_state
                .rectangle_animation()
                .vertical_animation
                .velocity,
            0.0
        );
        assert_eq!(
            scrolled_state
                .rectangle_animation()
                .vertical_animation
                .velocity,
            unscrolled_state
                .rectangle_animation()
                .vertical_animation
                .velocity
        );
        assert_eq!(
            scrolled_state.rectangle_animation().current_center.y,
            unscrolled_state.rectangle_animation().current_center.y
        );
    }

    #[test]
    fn disabled_trail_post_advance_clamp_at_target_edge_finishes_animation() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let cell_width = 8.5_f32;
        let horizontal_viewport = |scroll_px_x: f64| {
            CursorViewport::new(
                point(px(0.0), px(0.0)),
                Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(800.0), px(600.0)),
                },
                Pixels::ZERO,
                point(scroll_px_x / f64::from(cell_width), 0.0),
                point(scroll_px_x, 0.0),
                px(20.0),
                px(cell_width),
            )
        };
        let block = |column: u32, scroll_px_x: f64| {
            bounds_with_width(
                column as f32 * cell_width - scroll_px_x as f32,
                0.0,
                cell_width,
            )
        };

        state.update(
            logical_position(0, 14),
            block(14, 0.0),
            horizontal_viewport(0.0),
            false,
            now,
        );
        state.update(
            logical_position(0, 7),
            block(7, 0.0),
            horizontal_viewport(0.0),
            false,
            now,
        );
        state.update(
            logical_position(0, 0),
            block(0, 0.0),
            horizontal_viewport(0.0),
            false,
            now + Duration::from_millis(16),
        );
        state.update(
            logical_position(0, 8),
            block(8, 0.0),
            horizontal_viewport(0.0),
            false,
            now + Duration::from_millis(18),
        );

        // Scroll so column 8 lands flush with the left viewport edge (x = 0).
        let scroll_px_x = 8.0 * f64::from(cell_width);
        let result = state.update(
            logical_position(0, 8),
            block(8, scroll_px_x),
            horizontal_viewport(scroll_px_x),
            false,
            now + Duration::from_millis(34),
        );
        assert!(
            result.is_none(),
            "clamping onto the target at the viewport edge should finish the animation, got {:?}",
            result
        );
        assert!(!state.active);
        assert_eq!(state.current_positions()[0].x, 0.0);
    }
}
