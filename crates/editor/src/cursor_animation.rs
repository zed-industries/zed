// Cursor animation physics adapted from vscode-neovide-cursor:
// https://github.com/LengineerC/vscode-neovide-cursor
//
// Copyright (c) 2025 LengineerC
// Licensed under the MIT License:
// https://github.com/LengineerC/vscode-neovide-cursor/blob/main/LICENSE

use collections::HashMap;
use gpui::{Bounds, Pixels, Point, point, px, size};
use smallvec::SmallVec;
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
pub(crate) enum AnimatedCursor {
    Trail([Point<Pixels>; 4]),
    Rectangle(Bounds<Pixels>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CursorViewport {
    content_origin: Point<Pixels>,
    text_bounds: Bounds<Pixels>,
    visible_bounds: Bounds<Pixels>,
    scroll_position: Point<f64>,
    scroll_pixel_position: Point<f64>,
    line_height: Pixels,
    em_advance: Pixels,
    scale_factor: f32,
}

impl CursorViewport {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        content_origin: Point<Pixels>,
        text_bounds: Bounds<Pixels>,
        visible_bounds: Bounds<Pixels>,
        scroll_position: Point<f64>,
        scroll_pixel_position: Point<f64>,
        line_height: Pixels,
        em_advance: Pixels,
        scale_factor: f32,
    ) -> Self {
        Self {
            content_origin,
            text_bounds,
            visible_bounds,
            scroll_position,
            scroll_pixel_position,
            line_height,
            em_advance,
            scale_factor,
        }
    }

    fn is_finite(self) -> bool {
        f32::from(self.content_origin.x).is_finite()
            && f32::from(self.content_origin.y).is_finite()
            && f32::from(self.text_bounds.origin.x).is_finite()
            && f32::from(self.text_bounds.origin.y).is_finite()
            && f32::from(self.text_bounds.size.width).is_finite()
            && f32::from(self.text_bounds.size.height).is_finite()
            && f32::from(self.visible_bounds.origin.x).is_finite()
            && f32::from(self.visible_bounds.origin.y).is_finite()
            && f32::from(self.visible_bounds.size.width).is_finite()
            && f32::from(self.visible_bounds.size.height).is_finite()
            && self.scroll_position.x.is_finite()
            && self.scroll_position.y.is_finite()
            && self.scroll_pixel_position.x.is_finite()
            && self.scroll_pixel_position.y.is_finite()
            && f32::from(self.line_height).is_finite()
            && f32::from(self.em_advance).is_finite()
            && self.scale_factor.is_finite()
            && self.scale_factor > 0.0
    }

    fn has_same_layout(self, other: Self) -> bool {
        self.content_origin == other.content_origin
            && self.text_bounds == other.text_bounds
            && self.line_height == other.line_height
            && self.em_advance == other.em_advance
            && self.scale_factor == other.scale_factor
    }
}

/// Matches GPUI's `round_half_toward_zero` used by `Window::pixel_snap` and Taffy layout.
fn round_half_toward_zero(value: f32) -> f32 {
    (value.abs() - 0.5).ceil().copysign(value)
}

fn snap_device_pixel(logical: f32, scale_factor: f32) -> f32 {
    round_half_toward_zero(logical * scale_factor)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct DeviceRect {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

impl DeviceRect {
    fn from_geometry(geometry: CursorGeometry, scale_factor: f32) -> Self {
        let left = snap_device_pixel(geometry.origin.x, scale_factor);
        let top = snap_device_pixel(geometry.origin.y, scale_factor);
        let width = snap_device_pixel(geometry.width, scale_factor);
        let height = snap_device_pixel(geometry.height, scale_factor);
        Self {
            left,
            top,
            right: left + width,
            bottom: top + height,
        }
    }

    fn from_bounds(bounds: Bounds<Pixels>, scale_factor: f32) -> Self {
        let left = snap_device_pixel(bounds.origin.x.into(), scale_factor);
        let top = snap_device_pixel(bounds.origin.y.into(), scale_factor);
        let width = snap_device_pixel(bounds.size.width.into(), scale_factor);
        let height = snap_device_pixel(bounds.size.height.into(), scale_factor);
        Self {
            left,
            top,
            right: left + width,
            bottom: top + height,
        }
    }

    fn from_edges(bounds: Bounds<Pixels>, scale_factor: f32) -> Self {
        Self {
            left: snap_device_pixel(bounds.left().into(), scale_factor),
            top: snap_device_pixel(bounds.top().into(), scale_factor),
            right: snap_device_pixel(bounds.right().into(), scale_factor),
            bottom: snap_device_pixel(bounds.bottom().into(), scale_factor),
        }
    }

    fn intersect(self, other: Self) -> Self {
        Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        }
    }

    fn is_empty(self) -> bool {
        self.right <= self.left || self.bottom <= self.top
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
        let is_short_jump = horizontal_jump.abs() <= SHORT_MOVE_THRESHOLD
            && vertical_jump.abs() <= SPRING_RESET_EPSILON;

        let base_animation_length = if is_short_jump {
            ANIMATION_LENGTH_SECONDS.min(SHORT_ANIMATION_LENGTH_SECONDS)
        } else {
            ANIMATION_LENGTH_SECONDS
        };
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
struct AxisSpring {
    current: f32,
    target: f32,
    spring: DampedSpringAnimation,
    animation_length: f32,
}

impl AxisSpring {
    fn snap(&mut self, value: f32) {
        self.current = value;
        self.target = value;
        self.spring.reset();
    }

    fn translate(&mut self, delta: f32) {
        self.current += delta;
        self.target += delta;
    }

    fn set_current(&mut self, value: f32) {
        self.current = value;
        self.spring.position = self.target - value;
        self.spring.velocity = 0.0;
    }

    fn retarget_position(&mut self, target: f32, animation_length: f32) {
        self.animation_length = animation_length;
        if animation_length > ANIMATION_RESET_THRESHOLD_SECONDS {
            self.spring.reset();
        }
        self.target = target;
        self.spring.position = target - self.current;
    }

    fn retarget_size(&mut self, target: f32, animation_length: f32) {
        self.animation_length = animation_length;
        let new_position = target - self.current;
        if animation_length > ANIMATION_RESET_THRESHOLD_SECONDS
            || new_position * self.spring.velocity > 0.0
        {
            self.spring.reset();
        }
        self.target = target;
        self.spring.position = new_position;
    }

    fn update(&mut self, elapsed_seconds: f32) -> bool {
        self.spring.update(elapsed_seconds, self.animation_length);
        self.current = self.target - self.spring.position;
        self.is_active()
    }

    fn is_active(self) -> bool {
        self.spring.position.abs() > CORNER_ACTIVE_DISTANCE
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct RectangleAnimation {
    center_x: AxisSpring,
    center_y: AxisSpring,
    width: AxisSpring,
    height: AxisSpring,
}

impl RectangleAnimation {
    fn current_geometry(self) -> CursorGeometry {
        let width = self.width.current.max(0.0);
        let height = self.height.current.max(0.0);
        CursorGeometry {
            origin: AnimationPoint {
                x: self.center_x.current - width / 2.0,
                y: self.center_y.current - height / 2.0,
            },
            width,
            height,
        }
    }

    fn target_geometry(self) -> CursorGeometry {
        let width = self.width.target.max(0.0);
        let height = self.height.target.max(0.0);
        CursorGeometry {
            origin: AnimationPoint {
                x: self.center_x.target - width / 2.0,
                y: self.center_y.target - height / 2.0,
            },
            width,
            height,
        }
    }

    fn current_bounds(self) -> Bounds<Pixels> {
        let geometry = self.current_geometry();
        Bounds {
            origin: point(px(geometry.origin.x), px(geometry.origin.y)),
            size: size(px(geometry.width), px(geometry.height)),
        }
    }

    fn snap(&mut self, geometry: CursorGeometry) {
        let center = geometry.center();
        self.center_x.snap(center.x);
        self.center_y.snap(center.y);
        self.width.snap(geometry.width);
        self.height.snap(geometry.height);
    }

    fn translate(&mut self, delta: AnimationPoint) {
        self.center_x.translate(delta.x);
        self.center_y.translate(delta.y);
    }

    fn retarget(&mut self, geometry: CursorGeometry) {
        let target_center = geometry.center();
        let x_changed = !nearly_equal(target_center.x, self.center_x.target);
        let y_changed = !nearly_equal(target_center.y, self.center_y.target);
        let width_changed = !nearly_equal(geometry.width, self.width.target);
        let height_changed = !nearly_equal(geometry.height, self.height.target);

        let horizontal_jump =
            (target_center.x - self.center_x.target) / geometry.width.max(f32::EPSILON);
        let is_short_horizontal_move =
            !y_changed && !height_changed && horizontal_jump.abs() <= SHORT_MOVE_THRESHOLD;
        let move_duration = if is_short_horizontal_move {
            ANIMATION_LENGTH_SECONDS.min(SHORT_ANIMATION_LENGTH_SECONDS)
        } else {
            ANIMATION_LENGTH_SECONDS
        };

        if x_changed {
            self.center_x
                .retarget_position(target_center.x, move_duration);
        }
        if y_changed {
            self.center_y
                .retarget_position(target_center.y, move_duration);
        }
        if width_changed {
            self.width.retarget_size(geometry.width, move_duration);
        }
        if height_changed {
            self.height.retarget_size(geometry.height, move_duration);
        }
    }

    fn advance(&mut self, elapsed_seconds: f32) -> bool {
        let x_active = self.center_x.update(elapsed_seconds);
        let y_active = self.center_y.update(elapsed_seconds);
        let width_active = self.width.update(elapsed_seconds);
        let height_active = self.height.update(elapsed_seconds);
        self.width.current = self.width.current.max(0.0);
        self.height.current = self.height.current.max(0.0);
        x_active || y_active || width_active || height_active
    }

    fn is_active(self) -> bool {
        self.center_x.is_active()
            || self.center_y.is_active()
            || self.width.is_active()
            || self.height.is_active()
    }

    fn constrain(&mut self, viewport: CursorViewport, occluders: &[Bounds<Pixels>]) {
        let scale_factor = viewport.scale_factor;
        constrain_axis_to_viewport(
            &mut self.center_x,
            self.width.current.max(0.0),
            self.width.target.max(0.0),
            viewport.visible_bounds.left().into(),
            viewport.visible_bounds.right().into(),
            scale_factor,
        );
        constrain_axis_to_viewport(
            &mut self.center_y,
            self.height.current.max(0.0),
            self.height.target.max(0.0),
            viewport.visible_bounds.top().into(),
            viewport.visible_bounds.bottom().into(),
            scale_factor,
        );
        self.constrain_to_occluders(viewport.visible_bounds, occluders, scale_factor);
    }

    fn constrain_to_occluders(
        &mut self,
        visible_bounds: Bounds<Pixels>,
        occluders: &[Bounds<Pixels>],
        scale_factor: f32,
    ) {
        if occluders.is_empty() {
            return;
        }

        let visible_dev = DeviceRect::from_edges(visible_bounds, scale_factor);
        if visible_dev.is_empty() {
            return;
        }

        let occluder_rects: SmallVec<[DeviceRect; 8]> = occluders
            .iter()
            .filter_map(|bounds| {
                let rect = DeviceRect::from_bounds(*bounds, scale_factor).intersect(visible_dev);
                (!rect.is_empty()).then_some(rect)
            })
            .collect();
        if occluder_rects.is_empty() {
            return;
        }

        let target_vis =
            DeviceRect::from_geometry(self.target_geometry(), scale_factor).intersect(visible_dev);
        if target_vis.is_empty()
            || covering_vertical_band(target_vis, &occluder_rects).is_some()
            || covering_horizontal_band(target_vis, &occluder_rects).is_some()
        {
            return;
        }

        for _ in 0..=occluder_rects.len() {
            let mut moved = false;

            let cur_dev = DeviceRect::from_geometry(self.current_geometry(), scale_factor);
            let cur_vis = cur_dev.intersect(visible_dev);
            if cur_vis.is_empty() {
                break;
            }
            if let Some((band_top, band_bottom)) = covering_vertical_band(cur_vis, &occluder_rects)
            {
                moved |= exit_covering_band(
                    &mut self.center_y,
                    self.height.current.max(0.0),
                    (cur_dev.bottom - cur_dev.top).max(1.0),
                    (target_vis.top, target_vis.bottom),
                    (visible_dev.top, visible_dev.bottom),
                    (band_top, band_bottom),
                    scale_factor,
                );
            }

            let cur_dev = DeviceRect::from_geometry(self.current_geometry(), scale_factor);
            let cur_vis = cur_dev.intersect(visible_dev);
            if cur_vis.is_empty() {
                break;
            }
            if let Some((band_left, band_right)) =
                covering_horizontal_band(cur_vis, &occluder_rects)
            {
                moved |= exit_covering_band(
                    &mut self.center_x,
                    self.width.current.max(0.0),
                    (cur_dev.right - cur_dev.left).max(1.0),
                    (target_vis.left, target_vis.right),
                    (visible_dev.left, visible_dev.right),
                    (band_left, band_right),
                    scale_factor,
                );
            }

            if !moved {
                break;
            }
        }
    }
}

fn exit_covering_band(
    axis: &mut AxisSpring,
    current_size: f32,
    current_size_dev: f32,
    target_vis: (f32, f32),
    visible_span: (f32, f32),
    band: (f32, f32),
    scale_factor: f32,
) -> bool {
    if (axis.target - axis.current).abs() <= GEOMETRY_EPSILON {
        return false;
    }
    let new_center = if axis.target > axis.current {
        if target_vis.1 <= band.1 || band.1 >= visible_span.1 {
            return false;
        }
        let exit_origin_dev = band.1 + 1.0 - current_size_dev;
        (exit_origin_dev / scale_factor + current_size / 2.0).clamp(axis.current, axis.target)
    } else {
        if target_vis.0 >= band.0 || band.0 <= visible_span.0 {
            return false;
        }
        let exit_origin_dev = band.0 - 1.0;
        (exit_origin_dev / scale_factor + current_size / 2.0).clamp(axis.target, axis.current)
    };
    if (new_center - axis.current).abs() > f32::EPSILON {
        axis.set_current(new_center);
        true
    } else {
        false
    }
}

fn constrain_axis_to_viewport(
    axis: &mut AxisSpring,
    current_size: f32,
    target_size: f32,
    visible_min_logical: f32,
    visible_max_logical: f32,
    scale_factor: f32,
) {
    let visible_min = snap_device_pixel(visible_min_logical, scale_factor);
    let visible_max = snap_device_pixel(visible_max_logical, scale_factor);
    if visible_max <= visible_min {
        return;
    }

    let target_origin = snap_device_pixel(axis.target - target_size / 2.0, scale_factor);
    let target_size_dev = snap_device_pixel(target_size, scale_factor).max(1.0);
    let target_end = target_origin + target_size_dev;
    if target_end <= visible_min || target_origin >= visible_max {
        return;
    }

    let current_origin = snap_device_pixel(axis.current - current_size / 2.0, scale_factor);
    let current_size_dev = snap_device_pixel(current_size, scale_factor).max(1.0);

    let mut min_origin = if target_origin >= visible_min {
        visible_min
    } else {
        target_origin.max(visible_min + 1.0 - current_size_dev)
    };
    let mut max_origin = if target_end <= visible_max {
        visible_max - current_size_dev
    } else {
        (target_end - current_size_dev).min(visible_max - 1.0)
    };

    if min_origin > max_origin {
        min_origin = visible_min + 1.0 - current_size_dev;
        max_origin = visible_max - 1.0;
    }

    let clamped_origin = current_origin.clamp(min_origin, max_origin);
    if clamped_origin != current_origin {
        axis.set_current(clamped_origin / scale_factor + current_size / 2.0);
    }
}

fn covering_vertical_band(rect: DeviceRect, occluders: &[DeviceRect]) -> Option<(f32, f32)> {
    let mut spans: SmallVec<[(f32, f32); 8]> = occluders
        .iter()
        .filter(|occluder| occluder.left <= rect.left && occluder.right >= rect.right)
        .map(|occluder| (occluder.top, occluder.bottom))
        .collect();
    find_covering_band(&mut spans, rect.top, rect.bottom)
}

fn covering_horizontal_band(rect: DeviceRect, occluders: &[DeviceRect]) -> Option<(f32, f32)> {
    let mut spans: SmallVec<[(f32, f32); 8]> = occluders
        .iter()
        .filter(|occluder| occluder.top <= rect.top && occluder.bottom >= rect.bottom)
        .map(|occluder| (occluder.left, occluder.right))
        .collect();
    find_covering_band(&mut spans, rect.left, rect.right)
}

fn find_covering_band(
    spans: &mut SmallVec<[(f32, f32); 8]>,
    target_start: f32,
    target_end: f32,
) -> Option<(f32, f32)> {
    if spans.is_empty() {
        return None;
    }
    spans.sort_by(|left, right| left.0.total_cmp(&right.0));
    let mut band_start = spans[0].0;
    let mut band_end = spans[0].1;
    for &(start, end) in &spans[1..] {
        if start <= band_end {
            band_end = band_end.max(end);
        } else {
            if band_start <= target_start && band_end >= target_end {
                return Some((band_start, band_end));
            }
            band_start = start;
            band_end = end;
        }
    }
    (band_start <= target_start && band_end >= target_end).then_some((band_start, band_end))
}

#[derive(Clone)]
enum AnimationMode {
    Trail([Corner; 4]),
    Rectangle(RectangleAnimation),
}

impl AnimationMode {
    fn new(trail: bool) -> Self {
        const RELATIVE_POSITIONS: [AnimationPoint; 4] = [
            AnimationPoint { x: -0.5, y: -0.5 },
            AnimationPoint { x: 0.5, y: -0.5 },
            AnimationPoint { x: 0.5, y: 0.5 },
            AnimationPoint { x: -0.5, y: 0.5 },
        ];

        if trail {
            Self::Trail(RELATIVE_POSITIONS.map(Corner::new))
        } else {
            Self::Rectangle(RectangleAnimation::default())
        }
    }

    fn is_trail(&self) -> bool {
        matches!(self, Self::Trail(_))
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

    fn retarget(&mut self, geometry: CursorGeometry) {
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
            Self::Rectangle(rectangle) => rectangle.retarget(geometry),
        }
    }

    fn advance(&mut self, elapsed_seconds: f32, target_geometry: Option<CursorGeometry>) -> bool {
        match self {
            Self::Trail(corners) => {
                let max_trail_distance = target_geometry
                    .map(|geometry| geometry.width.max(geometry.height) * MAX_TRAIL_DISTANCE_FACTOR)
                    .unwrap_or_default();
                corners.iter_mut().fold(false, |active, corner| {
                    corner.update(elapsed_seconds, max_trail_distance) || active
                })
            }
            Self::Rectangle(rectangle) => rectangle.advance(elapsed_seconds),
        }
    }

    fn constrain(&mut self, viewport: CursorViewport, occluders: &[Bounds<Pixels>]) {
        if let Self::Rectangle(rectangle) = self {
            rectangle.constrain(viewport, occluders);
        }
    }

    fn is_active(&self) -> bool {
        match self {
            Self::Trail(corners) => corners.iter().any(|corner| {
                corner.horizontal_animation.position.abs() > CORNER_ACTIVE_DISTANCE
                    || corner.vertical_animation.position.abs() > CORNER_ACTIVE_DISTANCE
            }),
            Self::Rectangle(rectangle) => rectangle.is_active(),
        }
    }

    fn animated_cursor(&self) -> AnimatedCursor {
        match self {
            Self::Trail(corners) => {
                AnimatedCursor::Trail(corners.map(|corner| {
                    point(px(corner.current_position.x), px(corner.current_position.y))
                }))
            }
            Self::Rectangle(rectangle) => AnimatedCursor::Rectangle(rectangle.current_bounds()),
        }
    }
}

#[derive(Clone)]
pub(crate) struct CursorAnimationState {
    mode: AnimationMode,
    target_geometry: Option<CursorGeometry>,
    last_logical_position: Option<LogicalCursorPosition>,
    last_viewport: Option<CursorViewport>,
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

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn update(
        &mut self,
        selection_id: usize,
        logical_position: LogicalCursorPosition,
        target_bounds: Bounds<Pixels>,
        viewport: CursorViewport,
        occluders: &[Bounds<Pixels>],
        trail: bool,
        now: Instant,
    ) -> Option<AnimatedCursor> {
        self.states.entry(selection_id).or_default().update(
            logical_position,
            target_bounds,
            viewport,
            occluders,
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
    pub(crate) fn advance_test_clock(&mut self, elapsed: Duration) {
        for state in self.states.values_mut() {
            if let Some(last_frame_at) = &mut state.last_frame_at {
                *last_frame_at -= elapsed;
            }
        }
        if let Some(newest_state) = &mut self.newest_state
            && let Some(last_frame_at) = &mut newest_state.last_frame_at
        {
            *last_frame_at -= elapsed;
        }
    }
}

impl Default for CursorAnimationState {
    fn default() -> Self {
        Self {
            mode: AnimationMode::new(true),
            target_geometry: None,
            last_logical_position: None,
            last_viewport: None,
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
        occluders: &[Bounds<Pixels>],
        trail: bool,
        now: Instant,
    ) -> Option<AnimatedCursor> {
        let target_geometry = CursorGeometry::from_bounds(target_bounds);
        if !target_geometry.is_finite() || !viewport.is_finite() {
            self.reset();
            return None;
        }

        if self.mode.is_trail() != trail {
            self.mode = AnimationMode::new(trail);
            if let Some(previous_geometry) = self.target_geometry
                && !self.active
            {
                self.mode.snap(previous_geometry);
            } else {
                self.snap(logical_position, target_geometry, viewport, now);
                return None;
            }
        }

        let Some(mut previous_geometry) = self.target_geometry else {
            self.snap(logical_position, target_geometry, viewport, now);
            return None;
        };
        let Some(previous_viewport) = self.last_viewport else {
            self.snap(logical_position, target_geometry, viewport, now);
            return None;
        };

        let logical_position_changed = self.last_logical_position != Some(logical_position);
        let viewport_changed = previous_viewport != viewport;

        if viewport_changed {
            if !previous_viewport.has_same_layout(viewport) {
                self.snap(logical_position, target_geometry, viewport, now);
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
            self.snap(logical_position, target_geometry, viewport, now);
            return None;
        }

        self.last_logical_position = Some(logical_position);
        self.last_viewport = Some(viewport);
        self.target_geometry = Some(target_geometry);

        if logical_position_changed && geometry_changed {
            let elapsed = if self.active {
                self.elapsed_since_last_frame(now)
            } else {
                Duration::ZERO
            };
            self.mode.retarget(target_geometry);
            self.mode.constrain(viewport, occluders);
            self.advance(elapsed, viewport, occluders);
            self.last_frame_at = Some(now);
        } else if self.active {
            let elapsed = self.elapsed_since_last_frame(now);
            self.mode.constrain(viewport, occluders);
            self.advance(elapsed, viewport, occluders);
            self.last_frame_at = Some(now);
        }

        self.active.then(|| self.mode.animated_cursor())
    }

    fn translate(&mut self, delta: AnimationPoint) {
        self.mode.translate(delta);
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
        now: Instant,
    ) {
        self.mode.snap(geometry);
        self.target_geometry = Some(geometry);
        self.last_logical_position = Some(logical_position);
        self.last_viewport = Some(viewport);
        self.last_frame_at = Some(now);
        self.active = false;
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
        occluders: &[Bounds<Pixels>],
    ) {
        let elapsed_seconds = elapsed.as_secs_f32();
        self.active = self.mode.advance(elapsed_seconds, self.target_geometry);
        if self.active {
            self.mode.constrain(viewport, occluders);
            self.active = self.mode.is_active();
        }

        if !self.active
            && let Some(target_geometry) = self.target_geometry
        {
            self.mode.snap(target_geometry);
        }
    }
}

fn nearly_equal(left: f32, right: f32) -> bool {
    (left - right).abs() <= GEOMETRY_EPSILON
}

pub(crate) fn animated_corners_overlap_target(
    target_bounds: Bounds<Pixels>,
    corners: &[Point<Pixels>; 4],
) -> bool {
    let min_x = corners
        .iter()
        .map(|p| p.x)
        .min()
        .expect("the corners argument is a 4 item array, which should always have an x min");
    let max_x = corners
        .iter()
        .map(|p| p.x)
        .max()
        .expect("the corners argument is a 4 item array, which should always have an x max");
    let min_y = corners
        .iter()
        .map(|p| p.y)
        .min()
        .expect("the corners argument is a 4 item array, which should always have an y min");
    let max_y = corners
        .iter()
        .map(|p| p.y)
        .max()
        .expect("the corners argument is a 4 item array, which should always have an x max");
    let animated_bounds = Bounds::from_corners(point(min_x, min_y), point(max_x, max_y));

    animated_bounds.intersects(&target_bounds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::size;

    impl CursorAnimationState {
        fn corners(&self) -> &[Corner; 4] {
            match &self.mode {
                AnimationMode::Trail(corners) => corners,
                AnimationMode::Rectangle(_) => panic!("expected trail animation mode"),
            }
        }

        fn update_trail(
            &mut self,
            logical_position: LogicalCursorPosition,
            target_bounds: Bounds<Pixels>,
            viewport: CursorViewport,
            now: Instant,
        ) -> Option<[Point<Pixels>; 4]> {
            self.update(logical_position, target_bounds, viewport, &[], true, now)
                .map(|cursor| match cursor {
                    AnimatedCursor::Trail(corners) => corners,
                    AnimatedCursor::Rectangle(_) => panic!("expected trail cursor"),
                })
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
            text_bounds,
            point(0.0, scroll_y),
            point(0.0, scroll_y * 20.0),
            px(20.0),
            px(8.0),
            1.0,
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
        now: Instant,
    ) {
        for frame in 1..30 {
            state.update_trail(
                logical_position,
                target_bounds,
                viewport,
                now + Duration::from_millis(frame * 16),
            );
        }

        assert!(!state.active);
        let target_geometry = CursorGeometry::from_bounds(target_bounds);
        assert_eq!(
            state.corners().map(|corner| corner.current_position),
            state
                .corners()
                .map(|corner| corner.destination(target_geometry))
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
                .update_trail(
                    logical_position(1, 1),
                    bounds(10.0, 20.0),
                    viewport(0.0),
                    now,
                )
                .is_none()
        );
        assert!(!state.active);
        assert_eq!(state.corners()[0].current_position.x, 10.0);

        state.reset();
        assert!(state.target_geometry.is_none());
        assert!(state.last_logical_position.is_none());
    }

    #[test]
    fn mid_flight_retarget_starts_from_current_geometry() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update_trail(logical_position(0, 0), bounds(0.0, 0.0), viewport(0.0), now);
        state.update_trail(
            logical_position(0, 10),
            bounds(100.0, 0.0),
            viewport(0.0),
            now,
        );
        state.update_trail(
            logical_position(0, 10),
            bounds(100.0, 0.0),
            viewport(0.0),
            now + Duration::from_millis(16),
        );
        let position_before_retarget = state.corners().map(|corner| corner.current_position);

        state.update_trail(
            logical_position(0, 20),
            bounds(200.0, 0.0),
            viewport(0.0),
            now + Duration::from_millis(16),
        );
        assert_eq!(
            state.corners().map(|corner| corner.current_position),
            position_before_retarget
        );

        for frame in 2..30 {
            state.update_trail(
                logical_position(0, 20),
                bounds(200.0, 0.0),
                viewport(0.0),
                now + Duration::from_millis(frame * 16),
            );
        }
        assert!(!state.active);
        assert_eq!(state.corners()[0].current_position.x, 200.0);
    }

    #[test]
    fn short_horizontal_movement_uses_short_duration() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update_trail(logical_position(0, 0), bounds(0.0, 0.0), viewport(0.0), now);
        state.update_trail(logical_position(0, 1), bounds(4.0, 0.0), viewport(0.0), now);

        assert!((state.corners()[0].animation_length - 0.05).abs() < f32::EPSILON);
        assert!((state.corners()[3].animation_length - 0.045).abs() < f32::EPSILON);
        assert!((state.corners()[1].animation_length - 0.02).abs() < f32::EPSILON);
        assert!((state.corners()[2].animation_length - 0.02).abs() < f32::EPSILON);
    }

    #[test]
    fn short_mid_flight_retarget_preserves_momentum() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update_trail(logical_position(0, 0), bounds(0.0, 0.0), viewport(0.0), now);
        state.update_trail(logical_position(0, 1), bounds(4.0, 0.0), viewport(0.0), now);
        state.update_trail(
            logical_position(0, 1),
            bounds(4.0, 0.0),
            viewport(0.0),
            now + Duration::from_millis(16),
        );
        let velocity_before_retarget = state.corners()[0].horizontal_animation.velocity;
        assert_ne!(velocity_before_retarget, 0.0);

        state.update_trail(
            logical_position(0, 2),
            bounds(8.0, 0.0),
            viewport(0.0),
            now + Duration::from_millis(16),
        );

        assert_eq!(
            state.corners()[0].horizontal_animation.velocity,
            velocity_before_retarget
        );
    }

    #[test]
    fn movement_after_idle_starts_from_previous_geometry() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update_trail(logical_position(0, 0), bounds(0.0, 0.0), viewport(0.0), now);

        let corners = state
            .update_trail(
                logical_position(0, 1),
                bounds(4.0, 0.0),
                viewport(0.0),
                now + Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(corners[0].x, px(0.0));

        let corners = state
            .update_trail(
                logical_position(0, 1),
                bounds(4.0, 0.0),
                viewport(0.0),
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
        state.update_trail(
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 8.0),
            viewport(0.0),
            now,
        );

        assert!(
            state
                .update_trail(
                    logical_position(0, 1),
                    bounds_with_width(8.0, 0.0, 16.0),
                    viewport(0.0),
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
            now,
        );
    }

    #[test]
    fn moving_to_a_narrower_cursor_animates_and_converges() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update_trail(
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 16.0),
            viewport(0.0),
            now,
        );

        assert!(
            state
                .update_trail(
                    logical_position(0, 1),
                    bounds_with_width(16.0, 0.0, 8.0),
                    viewport(0.0),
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
            now,
        );
    }

    #[test]
    fn one_cell_movement_overlaps_target_only_after_advancing() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let target = bounds_with_width(8.0, 0.0, 8.0);
        state.update_trail(
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 8.0),
            viewport(0.0),
            now,
        );

        let corners = state
            .update_trail(logical_position(0, 1), target, viewport(0.0), now)
            .unwrap();
        assert!(!animated_corners_overlap_target(target, &corners));

        let corners = state
            .update_trail(
                logical_position(0, 1),
                target,
                viewport(0.0),
                now + Duration::from_millis(16),
            )
            .unwrap();
        assert!(animated_corners_overlap_target(target, &corners));

        let mut vertical_state = CursorAnimationState::default();
        let vertical_target = bounds_with_width(0.0, 20.0, 8.0);
        vertical_state.update_trail(
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 8.0),
            viewport(0.0),
            now,
        );
        let corners = vertical_state
            .update_trail(logical_position(1, 0), vertical_target, viewport(0.0), now)
            .unwrap();
        assert!(!animated_corners_overlap_target(vertical_target, &corners));

        let corners = vertical_state
            .update_trail(
                logical_position(1, 0),
                vertical_target,
                viewport(0.0),
                now + Duration::from_millis(16),
            )
            .unwrap();
        assert!(animated_corners_overlap_target(vertical_target, &corners));
    }

    #[test]
    fn geometry_change_without_logical_movement_snaps() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update_trail(
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 8.0),
            viewport(0.0),
            now,
        );

        assert!(
            state
                .update_trail(
                    logical_position(0, 0),
                    bounds_with_width(4.0, 0.0, 16.0),
                    viewport(0.0),
                    now + Duration::from_millis(16),
                )
                .is_none()
        );
        assert!(!state.active);
        assert_eq!(state.corners()[0].current_position.x, 4.0);
        assert_eq!(state.corners()[1].current_position.x, 20.0);
    }

    #[test]
    fn long_movement_ranks_leading_corners_ahead_of_trailing_corners() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update_trail(logical_position(0, 0), bounds(0.0, 0.0), viewport(0.0), now);
        state.update_trail(
            logical_position(0, 20),
            bounds(100.0, 0.0),
            viewport(0.0),
            now,
        );

        assert!(state.corners()[1].animation_length < state.corners()[0].animation_length);
        assert!(state.corners()[2].animation_length < state.corners()[3].animation_length);
    }

    #[test]
    fn diagonal_bar_jump_keeps_dimensionally_leading_edge_together() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update_trail(logical_position(0, 0), bounds(0.0, 0.0), viewport(0.0), now);
        state.update_trail(
            logical_position(10, 25),
            bounds(200.0, 200.0),
            viewport(0.0),
            now,
        );

        assert!(
            (state.corners()[1].animation_length - SNAP_ANIMATION_LENGTH_SECONDS).abs()
                < f32::EPSILON
        );
        assert!(
            (state.corners()[2].animation_length - SNAP_ANIMATION_LENGTH_SECONDS).abs()
                < f32::EPSILON
        );
        assert!(state.corners()[0].animation_length > SNAP_ANIMATION_LENGTH_SECONDS);
        assert!(state.corners()[3].animation_length > SNAP_ANIMATION_LENGTH_SECONDS);

        state.update_trail(
            logical_position(10, 25),
            bounds(200.0, 200.0),
            viewport(0.0),
            now + Duration::from_millis(16),
        );
        let leading_edge_height =
            state.corners()[2].current_position.y - state.corners()[1].current_position.y;
        assert!((leading_edge_height - 20.0).abs() < GEOMETRY_EPSILON);
    }

    #[test]
    fn moving_down_while_the_viewport_scrolls_starts_animation() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update_trail(logical_position(0, 0), bounds(0.0, 0.0), viewport(0.0), now);

        assert!(
            state
                .update_trail(logical_position(1, 0), bounds(0.0, 0.0), viewport(1.0), now,)
                .is_some()
        );
        assert!(state.active);
    }

    #[test]
    fn moving_up_while_the_viewport_scrolls_starts_animation() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update_trail(logical_position(1, 0), bounds(0.0, 0.0), viewport(1.0), now);

        assert!(
            state
                .update_trail(logical_position(0, 0), bounds(0.0, 0.0), viewport(0.0), now,)
                .is_some()
        );
        assert!(state.active);
    }

    #[test]
    fn scrolling_during_animation_preserves_motion_and_velocity() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        state.update_trail(logical_position(0, 0), bounds(0.0, 0.0), viewport(0.0), now);
        state.update_trail(
            logical_position(0, 10),
            bounds(100.0, 0.0),
            viewport(0.0),
            now,
        );
        state.update_trail(
            logical_position(0, 10),
            bounds(100.0, 0.0),
            viewport(0.0),
            now + Duration::from_millis(16),
        );
        assert!(state.active);
        let positions_before_scroll = state.corners().map(|corner| corner.current_position);
        let velocities_before_scroll = state.corners().map(|corner| {
            (
                corner.horizontal_animation.velocity,
                corner.vertical_animation.velocity,
            )
        });

        assert!(
            state
                .update_trail(
                    logical_position(0, 10),
                    bounds(100.0, -20.0),
                    viewport(1.0),
                    now + Duration::from_millis(16),
                )
                .is_some()
        );
        assert!(state.active);
        assert_eq!(
            state.corners().map(|corner| corner.current_position),
            positions_before_scroll.map(|position| AnimationPoint {
                x: position.x,
                y: position.y - 20.0,
            })
        );
        assert_eq!(
            state.corners().map(|corner| (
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
            state.update_trail(logical_position(0, 0), bounds(0.0, 0.0), viewport(0.0), now);
            state.update_trail(
                logical_position(0, 10),
                bounds(100.0, 0.0),
                viewport(0.0),
                now,
            );
            assert!(state.active);

            assert!(
                state
                    .update_trail(
                        logical_position(0, 10),
                        bounds(100.0, 0.0),
                        changed_viewport,
                        now + Duration::from_millis(16),
                    )
                    .is_none()
            );
            assert!(!state.active);
            assert_eq!(state.corners()[0].current_position.x, 100.0);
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
        let second_cursor_before = states
            .states
            .get(&2)
            .unwrap()
            .corners()
            .map(|corner| corner.current_position);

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
            states
                .states
                .get(&2)
                .unwrap()
                .corners()
                .map(|corner| corner.current_position),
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

    struct NoTrailHarness {
        state: CursorAnimationState,
        viewport: CursorViewport,
        now: Instant,
        logical: LogicalCursorPosition,
        target: Bounds<Pixels>,
        occluders: Vec<Bounds<Pixels>>,
    }

    impl NoTrailHarness {
        fn new(
            viewport_size: gpui::Size<Pixels>,
            line_height: f32,
            scale_factor: f32,
            start_pos: LogicalCursorPosition,
            start_bounds: Bounds<Pixels>,
        ) -> Self {
            let text_bounds = Bounds {
                origin: point(px(0.0), px(0.0)),
                size: viewport_size,
            };
            let viewport = CursorViewport::new(
                point(px(0.0), px(0.0)),
                text_bounds,
                text_bounds,
                point(0.0, 0.0),
                point(0.0, 0.0),
                px(line_height),
                px(8.0),
                scale_factor,
            );
            let now = Instant::now();
            let mut state = CursorAnimationState::default();
            assert!(
                state
                    .update(start_pos, start_bounds, viewport, &[], false, now)
                    .is_none()
            );
            Self {
                state,
                viewport,
                now,
                logical: start_pos,
                target: start_bounds,
                occluders: Vec::new(),
            }
        }

        fn set_visible_bounds(&mut self, visible_bounds: Bounds<Pixels>) {
            self.viewport.visible_bounds = visible_bounds;
        }

        fn set_scroll_pixels(&mut self, scroll_x: f64, scroll_y: f64) {
            let line_height = f64::from(self.viewport.line_height);
            let em_advance = f64::from(self.viewport.em_advance);
            self.viewport.scroll_pixel_position = point(scroll_x, scroll_y);
            self.viewport.scroll_position = point(scroll_x / em_advance, scroll_y / line_height);
        }

        fn move_to(
            &mut self,
            logical: LogicalCursorPosition,
            target: Bounds<Pixels>,
            dt: Duration,
        ) -> Option<Bounds<Pixels>> {
            self.now += dt;
            self.logical = logical;
            self.target = target;
            self.state
                .update(
                    self.logical,
                    self.target,
                    self.viewport,
                    &self.occluders,
                    false,
                    self.now,
                )
                .map(|cursor| match cursor {
                    AnimatedCursor::Rectangle(bounds) => bounds,
                    AnimatedCursor::Trail(_) => panic!("expected rectangle cursor"),
                })
        }

        fn tick(&mut self, dt: Duration) -> Option<Bounds<Pixels>> {
            self.move_to(self.logical, self.target, dt)
        }

        fn assert_not_covered(&self, rect: Bounds<Pixels>, context: &str) {
            let scale = self.viewport.scale_factor;
            let dev = DeviceRect::from_bounds(rect, scale);
            let vis = DeviceRect::from_edges(self.viewport.visible_bounds, scale);
            let clipped = dev.intersect(vis);
            assert!(
                !clipped.is_empty(),
                "{context}: cursor {dev:?} outside visible bounds {vis:?}"
            );
            let occluders: Vec<DeviceRect> = self
                .occluders
                .iter()
                .map(|bounds| DeviceRect::from_bounds(*bounds, scale).intersect(vis))
                .filter(|rect| !rect.is_empty())
                .collect();
            let has_visible_pixel = (clipped.top as i32..clipped.bottom as i32).any(|py| {
                (clipped.left as i32..clipped.right as i32).any(|px_i| {
                    let x = px_i as f32 + 0.5;
                    let y = py as f32 + 0.5;
                    !occluders.iter().any(|occluder| {
                        x >= occluder.left
                            && x <= occluder.right
                            && y >= occluder.top
                            && y <= occluder.bottom
                    })
                })
            });
            assert!(
                has_visible_pixel,
                "{context}: visible cursor {clipped:?} (from {dev:?}) completely covered by occluders {occluders:?}"
            );
        }
    }

    #[test]
    fn no_trail_glides_rigidly_and_ignores_max_trail_distance() {
        let mut harness = NoTrailHarness::new(
            size(px(3800.0), px(600.0)),
            8.0,
            1.0,
            logical_position(0, 0),
            Bounds::new(point(px(4.0), px(0.0)), size(px(2.0), px(8.0))),
        );

        let rect = harness
            .move_to(
                logical_position(0, 100),
                Bounds::new(point(px(2404.0), px(0.0)), size(px(2.0), px(8.0))),
                Duration::ZERO,
            )
            .expect("long horizontal jump should animate");
        assert_eq!(rect.origin.x, px(4.0));
        assert_eq!(rect.size, size(px(2.0), px(8.0)));

        let mut previous_x = rect.origin.x;
        for _ in 0..30 {
            if let Some(frame) = harness.tick(Duration::from_millis(16)) {
                assert_eq!(frame.size, size(px(2.0), px(8.0)));
                assert!(frame.origin.x >= previous_x);
                assert!(frame.right() <= px(3800.0));
                previous_x = frame.origin.x;
            }
        }
        assert!(!harness.state.active);
    }

    #[test]
    fn no_trail_width_changes_and_direction_reversal_never_invert_or_undershoot() {
        // Horizontal jump with width change (8 -> 16) stays non-inverted.
        let mut harness = NoTrailHarness::new(
            size(px(800.0), px(600.0)),
            20.0,
            1.0,
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 8.0),
        );
        harness
            .move_to(
                logical_position(0, 16),
                bounds_with_width(128.0, 0.0, 16.0),
                Duration::ZERO,
            )
            .expect("should animate");
        for _ in 0..10 {
            if let Some(rect) = harness.tick(Duration::from_millis(16)) {
                assert!(rect.size.width >= px(8.0) - px(GEOMETRY_EPSILON));
                assert!(rect.size.width <= px(16.0) + px(GEOMETRY_EPSILON));
            }
        }

        // Direction reversal mid-animation never inverts width.
        let mut harness = NoTrailHarness::new(
            size(px(800.0), px(600.0)),
            20.0,
            1.0,
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 8.0),
        );
        harness.move_to(
            logical_position(0, 12),
            bounds_with_width(96.0, 0.0, 16.0),
            Duration::ZERO,
        );
        harness.tick(Duration::from_micros(16_655));
        harness.move_to(
            logical_position(0, 5),
            bounds_with_width(40.0, 0.0, 8.0),
            Duration::ZERO,
        );
        for _ in 0..10 {
            if let Some(rect) = harness.tick(Duration::from_millis(16)) {
                assert!(rect.size.width > px(0.0));
                assert!(rect.left() < rect.right());
            }
        }

        // Size direction reversal (32 -> 8, then -> 16) grows monotonically without undershooting.
        let mut harness = NoTrailHarness::new(
            size(px(800.0), px(600.0)),
            20.0,
            1.0,
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 32.0),
        );
        harness.move_to(
            logical_position(0, 1),
            bounds_with_width(32.0, 0.0, 8.0),
            Duration::ZERO,
        );
        harness.tick(Duration::from_millis(16));
        let at_retarget = harness.tick(Duration::from_millis(16)).unwrap();
        let width_at_retarget = at_retarget.size.width;
        assert!(width_at_retarget < px(16.0));
        harness.move_to(
            logical_position(0, 2),
            bounds_with_width(40.0, 0.0, 16.0),
            Duration::ZERO,
        );
        let mut previous_width = width_at_retarget;
        for _ in 0..10 {
            if let Some(rect) = harness.tick(Duration::from_millis(16)) {
                assert!(
                    rect.size.width >= previous_width - px(GEOMETRY_EPSILON)
                        && rect.size.width <= px(16.0) + px(GEOMETRY_EPSILON),
                    "width should move monotonically from {width_at_retarget:?} to 16, got {:?}",
                    rect.size.width
                );
                previous_width = rect.size.width;
            }
        }
    }

    #[test]
    fn no_trail_retargeting_one_axis_preserves_other_axis_trajectory() {
        let mut baseline = NoTrailHarness::new(
            size(px(800.0), px(800.0)),
            23.0,
            1.0,
            logical_position(0, 2),
            Bounds::new(point(px(16.0), px(0.0)), size(px(2.0), px(23.0))),
        );
        baseline
            .move_to(
                logical_position(26, 2),
                Bounds::new(point(px(16.0), px(598.0)), size(px(2.0), px(23.0))),
                Duration::ZERO,
            )
            .expect("baseline vertical move should animate");
        let base_33 = baseline.tick(Duration::from_millis(33)).unwrap().origin.y;
        let base_66 = baseline.tick(Duration::from_millis(33)).unwrap().origin.y;
        let base_99 = baseline.tick(Duration::from_millis(33)).unwrap().origin.y;

        // Both short (16px = 8 bar widths) and long (17px = 8.5 bar widths) horizontal retargets
        // must leave the ongoing vertical trajectory completely unchanged.
        for dx in [16.0_f32, 17.0, 200.0] {
            let mut interrupted = NoTrailHarness::new(
                size(px(800.0), px(800.0)),
                23.0,
                1.0,
                logical_position(0, 2),
                Bounds::new(point(px(16.0), px(0.0)), size(px(2.0), px(23.0))),
            );
            interrupted
                .move_to(
                    logical_position(26, 2),
                    Bounds::new(point(px(16.0), px(598.0)), size(px(2.0), px(23.0))),
                    Duration::ZERO,
                )
                .expect("should animate");
            let y_33 = interrupted
                .tick(Duration::from_millis(33))
                .unwrap()
                .origin
                .y;
            assert_eq!(y_33, base_33);

            interrupted.move_to(
                logical_position(26, 4),
                Bounds::new(point(px(16.0 + dx), px(598.0)), size(px(2.0), px(23.0))),
                Duration::ZERO,
            );
            let y_66 = interrupted
                .tick(Duration::from_millis(33))
                .unwrap()
                .origin
                .y;
            let y_99 = interrupted
                .tick(Duration::from_millis(33))
                .unwrap()
                .origin
                .y;
            assert_eq!(y_66, base_66, "vertical y at 66ms changed for dx={dx}");
            assert_eq!(y_99, base_99, "vertical y at 99ms changed for dx={dx}");
        }
    }

    #[test]
    fn no_trail_repeated_paging_stays_visible_and_animates_every_step() {
        let line_height = 20.0_f32;
        let visible_rows = 10_u32;
        let scroll_margin = 3_u32;
        let sticky_top = 3.0 * line_height;
        let mut harness = NoTrailHarness::new(
            size(px(800.0), px(visible_rows as f32 * line_height)),
            line_height,
            1.0,
            logical_position(3, 0),
            bounds(0.0, 3.0 * line_height),
        );
        harness.set_visible_bounds(Bounds::from_corners(
            point(px(0.0), px(sticky_top)),
            point(px(800.0), px(visible_rows as f32 * line_height)),
        ));

        let mut row = 3_u32;
        for step in 0..20 {
            row += visible_rows;
            let scroll_row = row - (visible_rows - scroll_margin);
            let screen_y = (row - scroll_row) as f32 * line_height;
            harness.set_scroll_pixels(0.0, scroll_row as f64 * line_height as f64);
            let frame0 = harness
                .move_to(
                    logical_position(row, 0),
                    bounds(0.0, screen_y),
                    Duration::from_millis(16),
                )
                .expect("paging should animate");
            harness.assert_not_covered(frame0, &format!("page down step {step} frame 0"));

            let frame1 = harness
                .tick(Duration::from_millis(16))
                .expect("paging should keep animating");
            harness.assert_not_covered(frame1, &format!("page down step {step} frame 1"));
        }
    }

    #[test]
    fn no_trail_scroll_only_and_velocity_throw_stay_in_viewport() {
        // Scroll-only translation during active animation keeps cursor visible.
        let mut harness = NoTrailHarness::new(
            size(px(800.0), px(600.0)),
            20.0,
            1.0,
            logical_position(0, 0),
            bounds(0.0, 0.0),
        );
        harness.set_scroll_pixels(0.0, 40.0);
        harness
            .move_to(logical_position(29, 0), bounds(0.0, 540.0), Duration::ZERO)
            .expect("should animate");
        for _ in 0..3 {
            harness.tick(Duration::from_millis(16));
        }
        // ScrollCursorTop to y = 60 (below a 3-row scroll margin) keeps the cursor visible and
        // animating from y = 0 toward y = 60 rather than disappearing off-top.
        harness.set_scroll_pixels(0.0, 520.0);
        let frame = harness
            .move_to(
                logical_position(29, 0),
                bounds(0.0, 60.0),
                Duration::from_millis(16),
            )
            .expect("should remain active");
        harness.assert_not_covered(frame, "scroll-only after ScrollCursorTop");

        // Scrolling target all the way to y = 0 clamps current to y = 0 and settles cleanly there.
        harness.set_scroll_pixels(0.0, 580.0);
        assert!(
            harness
                .move_to(
                    logical_position(29, 0),
                    bounds(0.0, 0.0),
                    Duration::from_millis(16),
                )
                .is_none()
        );

        // Post-advance velocity throw is also clamped into viewport.
        let mut harness = NoTrailHarness::new(
            size(px(800.0), px(600.0)),
            20.0,
            1.0,
            logical_position(0, 14),
            bounds_with_width(119.0, 0.0, 8.5),
        );
        harness.move_to(
            logical_position(0, 7),
            bounds_with_width(59.5, 0.0, 8.5),
            Duration::ZERO,
        );
        harness.move_to(
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 8.5),
            Duration::from_millis(16),
        );
        harness.move_to(
            logical_position(0, 8),
            bounds_with_width(70.98, 0.0, 8.5),
            Duration::from_millis(2),
        );
        harness.set_scroll_pixels(70.0, 0.0);
        let frame = harness
            .move_to(
                logical_position(0, 8),
                bounds_with_width(0.98, 0.0, 8.5),
                Duration::from_millis(16),
            )
            .expect("should remain active");
        harness.assert_not_covered(frame, "post-advance velocity throw");
    }

    #[test]
    fn no_trail_partially_visible_target_preserves_equal_width_and_shows_narrower_cursor() {
        // Equal-width partially visible cursors are not shifted.
        let mut equal = NoTrailHarness::new(
            size(px(800.0), px(600.0)),
            20.0,
            1.0,
            logical_position(0, 0),
            bounds_with_width(-4.0, 0.0, 8.0),
        );
        let frame = equal
            .move_to(
                logical_position(1, 0),
                bounds_with_width(-4.0, 20.0, 8.0),
                Duration::ZERO,
            )
            .expect("should animate");
        assert_eq!(frame.origin.x, px(-4.0));

        // Narrower-to-wider block on partially scrolled column overlaps viewport immediately.
        let mut widening = NoTrailHarness::new(
            size(px(800.0), px(600.0)),
            20.0,
            1.0,
            logical_position(0, 0),
            bounds_with_width(-12.0, 0.0, 8.0),
        );
        let frame = widening
            .move_to(
                logical_position(1, 0),
                bounds_with_width(-12.0, 20.0, 16.0),
                Duration::ZERO,
            )
            .expect("should animate");
        widening.assert_not_covered(frame, "narrower-to-wider partially visible frame 0");
    }

    #[test]
    fn no_trail_edge_insets_constrain_and_relax_dynamically() {
        // Right inset (minimap / vertical scrollbar) and bottom inset (horizontal scrollbar).
        for (start, target, inset_bounds, full_bounds) in [
            (
                Bounds::new(point(px(1604.0), px(0.0)), size(px(2.0), px(20.0))),
                Bounds::new(point(px(500.0), px(0.0)), size(px(2.0), px(20.0))),
                Bounds::from_corners(point(px(0.0), px(0.0)), point(px(510.0), px(600.0))),
                Bounds::from_corners(point(px(0.0), px(0.0)), point(px(600.0), px(600.0))),
            ),
            (
                Bounds::new(point(px(0.0), px(156.0)), size(px(2.0), px(6.0))),
                Bounds::new(point(px(0.0), px(138.0)), size(px(2.0), px(6.0))),
                Bounds::from_corners(point(px(0.0), px(0.0)), point(px(600.0), px(147.0))),
                Bounds::from_corners(point(px(0.0), px(0.0)), point(px(600.0), px(162.0))),
            ),
        ] {
            let mut harness = NoTrailHarness::new(
                full_bounds.size,
                f32::from(start.size.height),
                1.0,
                logical_position(0, 100),
                start,
            );
            harness.set_visible_bounds(inset_bounds);
            let frame0 = harness
                .move_to(logical_position(0, 10), target, Duration::ZERO)
                .expect("should animate");
            harness.assert_not_covered(frame0, "inset frame 0");

            harness.set_visible_bounds(full_bounds);
            let frame1 = harness
                .tick(Duration::from_millis(16))
                .expect("removing inset should not snap animation");
            harness.assert_not_covered(frame1, "after inset removed");
        }
    }

    #[test]
    fn no_trail_occluders_prevent_hiding_without_backwards_or_skipping_across_scales() {
        // Multi-occluder jump (file 1 -> file 7 across 6 headers) steps past only the covering
        // header, never moves backwards, and is unaffected by 1px scroll.
        for scale in [1.0_f32, 1.25, 1.75, 2.0] {
            let line_height = 23.0_f32;
            let mut harness = NoTrailHarness::new(
                size(px(800.0), px(700.0)),
                line_height,
                scale,
                logical_position(2, 0),
                Bounds::new(point(px(10.0), px(46.0)), size(px(8.0), px(line_height))),
            );
            // 6 headers separating 7 one-line files (each 3 rows = 69px apart, card 38px tall).
            harness.occluders = (1..=6)
                .map(|index| {
                    let top = index as f32 * 69.0 + 4.0;
                    Bounds::new(point(px(4.0), px(top)), size(px(780.0), px(38.0)))
                })
                .collect();

            let target = Bounds::new(point(px(10.0), px(460.0)), size(px(8.0), px(line_height)));
            let frame0 = harness
                .move_to(logical_position(20, 0), target, Duration::ZERO)
                .expect("should animate");
            harness.assert_not_covered(frame0, "multi-header frame 0");

            let mut previous_y = frame0.origin.y;
            let mut saw_mid_range = false;
            for step in 1..20 {
                if let Some(frame) = harness.tick(Duration::from_millis(16)) {
                    harness.assert_not_covered(frame, &format!("scale={scale} step={step}"));
                    assert!(
                        frame.origin.y >= previous_y - px(GEOMETRY_EPSILON),
                        "cursor moved backwards at scale={scale} step={step}: {:?} < {:?}",
                        frame.origin.y,
                        previous_y
                    );
                    if frame.origin.y > px(80.0) && frame.origin.y < px(350.0) {
                        saw_mid_range = true;
                    }
                    previous_y = frame.origin.y;
                }
            }
            assert!(
                saw_mid_range,
                "cursor should traverse intermediate space instead of skipping to destination (scale={scale})"
            );
        }

        // Alternating Up/Down across an opaque custom block without scrolling stays visible and
        // never moves backwards.
        let line_height = 23.0_f32;
        let mut harness = NoTrailHarness::new(
            size(px(800.0), px(400.0)),
            line_height,
            1.0,
            logical_position(3, 0),
            Bounds::new(point(px(10.0), px(69.0)), size(px(2.0), px(line_height))),
        );
        harness.occluders = vec![Bounds::new(
            point(px(0.0), px(92.0)),
            size(px(800.0), px(126.0)),
        )];

        for step in 0..10 {
            let (logical, target_y) = if step % 2 == 0 {
                (logical_position(4, 0), 218.0_f32)
            } else {
                (logical_position(3, 0), 69.0_f32)
            };
            let target = Bounds::new(
                point(px(10.0), px(target_y)),
                size(px(2.0), px(line_height)),
            );
            let frame0 = harness
                .move_to(logical, target, Duration::from_millis(33))
                .expect("alternating across block should animate");
            harness.assert_not_covered(frame0, &format!("alt step {step} frame 0"));
            let frame1 = harness
                .tick(Duration::from_millis(33))
                .expect("should keep animating");
            harness.assert_not_covered(frame1, &format!("alt step {step} frame 1"));
        }

        // Stacked adjacent occluders merge cleanly into one covering band.
        let mut stacked = NoTrailHarness::new(
            size(px(800.0), px(400.0)),
            20.0,
            1.0,
            logical_position(0, 0),
            bounds(10.0, 0.0),
        );
        stacked.occluders = vec![
            Bounds::new(point(px(0.0), px(20.0)), size(px(800.0), px(40.0))),
            Bounds::new(point(px(0.0), px(60.0)), size(px(800.0), px(40.0))),
        ];
        stacked.move_to(logical_position(6, 0), bounds(10.0, 120.0), Duration::ZERO);
        for step in 1..15 {
            if let Some(frame) = stacked.tick(Duration::from_millis(16)) {
                stacked.assert_not_covered(frame, &format!("stacked step {step}"));
            }
        }

        // Cursor partially clipped by viewport edge + covered by an occluder on its visible side
        // still keeps at least one unoccluded visible pixel (right edge and bottom edge at 1.2x).
        let mut right_clipped = NoTrailHarness::new(
            size(px(400.0), px(300.0)),
            23.0,
            1.2,
            logical_position(0, 0),
            Bounds::new(point(px(396.0), px(67.0)), size(px(16.0), px(23.0))),
        );
        right_clipped.set_visible_bounds(Bounds::from_corners(
            point(px(40.0), px(42.0)),
            point(px(400.0), px(300.0)),
        ));
        right_clipped.occluders = vec![Bounds::new(
            point(px(0.0), px(100.0)),
            size(px(400.0), px(80.0)),
        )];
        right_clipped.move_to(
            logical_position(8, 0),
            Bounds::new(point(px(387.0), px(200.0)), size(px(16.0), px(23.0))),
            Duration::ZERO,
        );
        for step in 1..15 {
            if let Some(frame) = right_clipped.tick(Duration::from_millis(16)) {
                right_clipped.assert_not_covered(frame, &format!("right clipped step {step}"));
            }
        }

        let mut bottom_clipped = NoTrailHarness::new(
            size(px(400.0), px(300.0)),
            23.0,
            1.2,
            logical_position(14, 0),
            Bounds::new(point(px(237.0), px(334.0)), size(px(16.0), px(23.0))),
        );
        bottom_clipped.occluders = vec![Bounds::new(
            point(px(4.0), px(266.0)),
            size(px(392.0), px(35.0)),
        )];
        let frame0 = bottom_clipped
            .move_to(
                logical_position(12, 0),
                Bounds::new(point(px(388.0), px(284.0)), size(px(8.0), px(23.0))),
                Duration::ZERO,
            )
            .expect("should animate");
        bottom_clipped.assert_not_covered(frame0, "bottom clipped frame 0");

        // Diagonal move across a partial-width occluder exits along the axis whose target escapes
        // the block without snapping the other axis to its target.
        let mut diag = NoTrailHarness::new(
            size(px(400.0), px(300.0)),
            23.0,
            1.0,
            logical_position(6, 6),
            Bounds::new(point(px(50.0), px(140.0)), size(px(8.0), px(23.0))),
        );
        diag.occluders = vec![Bounds::new(
            point(px(100.0), px(100.0)),
            size(px(100.0), px(100.0)),
        )];
        diag.move_to(
            logical_position(6, 30),
            Bounds::new(point(px(250.0), px(150.0)), size(px(8.0), px(23.0))),
            Duration::ZERO,
        );
        let frame1 = diag
            .tick(Duration::from_millis(33))
            .expect("should animate");
        diag.assert_not_covered(frame1, "diagonal partial occluder frame 1");
        assert!(
            frame1.origin.y < px(149.0),
            "vertical axis should not snap to target y=150 while exiting horizontally, got {:?}",
            frame1.origin.y
        );
    }

    #[test]
    fn toggling_trail_switches_animation_mode() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let vp = viewport(0.0);

        state.update(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            vp,
            &[],
            false,
            now,
        );
        let rect = state
            .update(
                logical_position(0, 10),
                bounds(100.0, 0.0),
                vp,
                &[],
                false,
                now,
            )
            .expect("should animate as rectangle");
        assert!(matches!(rect, AnimatedCursor::Rectangle(_)));

        // Toggling mid-animation snaps cleanly and clears active state.
        assert!(
            state
                .update(
                    logical_position(0, 10),
                    bounds(100.0, 0.0),
                    vp,
                    &[],
                    true,
                    now + Duration::from_millis(16),
                )
                .is_none()
        );
        assert!(!state.active);

        // Next movement animates as Trail, and toggling back mid-flight snaps cleanly too.
        let trail = state
            .update(
                logical_position(0, 20),
                bounds(200.0, 0.0),
                vp,
                &[],
                true,
                now + Duration::from_millis(32),
            )
            .expect("should animate as trail");
        assert!(matches!(trail, AnimatedCursor::Trail(_)));
        assert!(
            state
                .update(
                    logical_position(0, 20),
                    bounds(200.0, 0.0),
                    vp,
                    &[],
                    false,
                    now + Duration::from_millis(48),
                )
                .is_none()
        );
        assert!(!state.active);

        // Idle toggle (false -> true) converts mode and animates as Trail on the next move.
        let trail_after_idle = state
            .update(
                logical_position(0, 30),
                bounds(300.0, 0.0),
                vp,
                &[],
                true,
                now + Duration::from_millis(64),
            )
            .expect("should animate as trail after idle toggle");
        assert!(matches!(trail_after_idle, AnimatedCursor::Trail(_)));
    }
}
