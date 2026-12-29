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

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct DeviceRect {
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
            right: (left + width).max(left),
            bottom: (top + height).max(top),
        }
    }

    pub(crate) fn from_bounds(bounds: Bounds<Pixels>, scale_factor: f32) -> Self {
        Self::from_geometry(CursorGeometry::from_bounds(bounds), scale_factor)
    }

    fn from_edges(bounds: Bounds<Pixels>, scale_factor: f32) -> Self {
        Self {
            left: snap_device_pixel(bounds.left().into(), scale_factor),
            top: snap_device_pixel(bounds.top().into(), scale_factor),
            right: snap_device_pixel(bounds.right().into(), scale_factor),
            bottom: snap_device_pixel(bounds.bottom().into(), scale_factor),
        }
    }

    /// Matches GPUI's `Window::cover_bounds` used by `Window::snapped_content_mask`.
    pub(crate) fn from_cover_bounds(bounds: Bounds<Pixels>, scale_factor: f32) -> Self {
        if bounds.is_empty() {
            return Self::default();
        }
        let left = (f32::from(bounds.left()) * scale_factor).floor();
        let top = (f32::from(bounds.top()) * scale_factor).floor();
        let right = (f32::from(bounds.right()) * scale_factor).ceil().max(left);
        let bottom = (f32::from(bounds.bottom()) * scale_factor).ceil().max(top);
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub(crate) fn intersect(self, other: Self) -> Self {
        Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        }
    }

    pub(crate) fn is_empty(self) -> bool {
        self.right <= self.left || self.bottom <= self.top
    }

    fn area(self) -> f32 {
        (self.right - self.left).max(0.0) * (self.bottom - self.top).max(0.0)
    }

    /// Derives a logical content mask whose intersection with `parent_mask` rounds via GPUI's
    /// outward `cover_bounds` to the exact visible device-pixel intersection of `self` and
    /// `parent_mask`.
    pub(crate) fn to_content_mask(
        self,
        parent_mask: Bounds<Pixels>,
        scale_factor: f32,
    ) -> Option<Bounds<Pixels>> {
        if !scale_factor.is_finite() || scale_factor <= 0.0 || self.is_empty() {
            return None;
        }
        let parent_device = Self::from_cover_bounds(parent_mask, scale_factor);
        let (x, width) = axis_content_mask(
            (self.left, self.right),
            (parent_device.left, parent_device.right),
            (parent_mask.origin.x.into(), parent_mask.size.width.into()),
            scale_factor,
        )?;
        let (y, height) = axis_content_mask(
            (self.top, self.bottom),
            (parent_device.top, parent_device.bottom),
            (parent_mask.origin.y.into(), parent_mask.size.height.into()),
            scale_factor,
        )?;
        Some(Bounds {
            origin: point(px(x), px(y)),
            size: size(px(width), px(height)),
        })
    }
}

fn axis_content_mask(
    (desired_min, desired_max): (f32, f32),
    (parent_min, parent_max): (f32, f32),
    (parent_origin, parent_size): (f32, f32),
    scale_factor: f32,
) -> Option<(f32, f32)> {
    let visible_min = desired_min.max(parent_min);
    let visible_max = desired_max.min(parent_max);
    if !visible_min.is_finite() || !visible_max.is_finite() || visible_max <= visible_min {
        return None;
    }

    let parent_end = parent_origin + parent_size;
    let mask_start = if desired_min <= parent_min {
        parent_origin
    } else {
        let mut value = visible_min / scale_factor;
        while value * scale_factor < visible_min {
            value = value.next_up();
        }
        value
    };
    let mut mask_end = if desired_max >= parent_max {
        parent_end
    } else {
        let mut value = visible_max / scale_factor;
        while value * scale_factor > visible_max {
            value = value.next_down();
        }
        value
    };

    while mask_end > mask_start {
        let mask_size = mask_end - mask_start;
        let combined_origin = mask_start.max(parent_origin);
        let combined_end = (mask_start + mask_size)
            .min(parent_end)
            .max(combined_origin);
        let combined_size = combined_end - combined_origin;
        if combined_size <= 0.0 {
            return None;
        }
        if (combined_origin + combined_size) * scale_factor <= visible_max {
            return Some((mask_start, mask_size));
        }
        mask_end = mask_end.next_down();
    }

    None
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Occluders {
    visible_device: DeviceRect,
    rects: SmallVec<[DeviceRect; 8]>,
}

impl Occluders {
    pub(crate) fn new(
        visible_bounds: Bounds<Pixels>,
        occluders: &[Bounds<Pixels>],
        scale_factor: f32,
    ) -> Self {
        if occluders.is_empty() {
            return Self::default();
        }
        let visible_device = DeviceRect::from_edges(visible_bounds, scale_factor);
        if visible_device.is_empty() {
            return Self::default();
        }
        let rects: SmallVec<[DeviceRect; 8]> = occluders
            .iter()
            .filter_map(|bounds| {
                let rect = DeviceRect::from_bounds(*bounds, scale_factor).intersect(visible_device);
                (!rect.is_empty()).then_some(rect)
            })
            .collect();
        if rects.is_empty() {
            return Self::default();
        }
        Self {
            visible_device,
            rects,
        }
    }

    fn is_empty(&self) -> bool {
        self.rects.is_empty()
    }

    fn covered_area(&self, rect: DeviceRect) -> f32 {
        let mut overlaps: SmallVec<[DeviceRect; 4]> = SmallVec::new();
        for &occluder in &self.rects {
            let overlap = occluder.intersect(rect);
            if !overlap.is_empty() {
                overlaps.push(overlap);
            }
        }
        match overlaps.as_slice() {
            [] => 0.0,
            [only] => only.area(),
            _ => union_area(&overlaps),
        }
    }

    fn is_more_than_half_covered(&self, rect: DeviceRect) -> bool {
        self.covered_area(rect) * 2.0 > rect.area()
    }

    fn is_fully_covered(&self, rect: DeviceRect) -> bool {
        self.covered_area(rect) >= rect.area()
    }

    fn next_exit_edge(
        &self,
        rect: DeviceRect,
        target: DeviceRect,
        vertical: bool,
        moving_forward: bool,
    ) -> Option<f32> {
        let (target_start, target_end, visible_start, visible_end) = if vertical {
            (
                target.top,
                target.bottom,
                self.visible_device.top,
                self.visible_device.bottom,
            )
        } else {
            (
                target.left,
                target.right,
                self.visible_device.left,
                self.visible_device.right,
            )
        };
        let mut exit_edge: Option<f32> = None;
        for &occluder in &self.rects {
            if occluder.intersect(rect).is_empty() {
                continue;
            }
            if moving_forward {
                let end = if vertical {
                    occluder.bottom
                } else {
                    occluder.right
                };
                if end < visible_end && target_end > end {
                    exit_edge = Some(exit_edge.map_or(end, |best| best.min(end)));
                }
            } else {
                let start = if vertical {
                    occluder.top
                } else {
                    occluder.left
                };
                if start > visible_start && target_start < start {
                    exit_edge = Some(exit_edge.map_or(start, |best| best.max(start)));
                }
            }
        }
        exit_edge
    }
}

fn union_area(rects: &[DeviceRect]) -> f32 {
    let mut x_edges: SmallVec<[f32; 8]> = SmallVec::with_capacity(rects.len() * 2);
    for rect in rects {
        x_edges.push(rect.left);
        x_edges.push(rect.right);
    }
    x_edges.sort_by(f32::total_cmp);
    x_edges.dedup();

    let mut vertical_spans: SmallVec<[(f32, f32); 4]> = SmallVec::new();
    let mut total_area = 0.0;
    for pair in x_edges.windows(2) {
        let (strip_left, strip_right) = (pair[0], pair[1]);
        let strip_width = strip_right - strip_left;
        if strip_width <= 0.0 {
            continue;
        }
        vertical_spans.clear();
        for rect in rects {
            if rect.left <= strip_left && rect.right >= strip_right {
                vertical_spans.push((rect.top, rect.bottom));
            }
        }
        if vertical_spans.is_empty() {
            continue;
        }
        vertical_spans.sort_by(|left, right| left.0.total_cmp(&right.0));
        let mut merged_top = vertical_spans[0].0;
        let mut merged_bottom = vertical_spans[0].1;
        let mut covered_height = 0.0;
        for &(top, bottom) in &vertical_spans[1..] {
            if top <= merged_bottom {
                merged_bottom = merged_bottom.max(bottom);
            } else {
                covered_height += merged_bottom - merged_top;
                merged_top = top;
                merged_bottom = bottom;
            }
        }
        covered_height += merged_bottom - merged_top;
        total_area += strip_width * covered_height;
    }
    total_area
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

    fn retarget(&mut self, target: f32, animation_length: f32, reset_velocity: bool) {
        self.animation_length = animation_length;
        if reset_velocity {
            self.spring.reset();
        }
        self.target = target;
        self.spring.position = target - self.current;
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
        CursorGeometry {
            origin: AnimationPoint {
                x: self.center_x.current - self.width.current / 2.0,
                y: self.center_y.current - self.height.current / 2.0,
            },
            width: self.width.current,
            height: self.height.current,
        }
    }

    fn target_geometry(self) -> CursorGeometry {
        CursorGeometry {
            origin: AnimationPoint {
                x: self.center_x.target - self.width.target / 2.0,
                y: self.center_y.target - self.height.target / 2.0,
            },
            width: self.width.target,
            height: self.height.target,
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

        let reset_position_velocity = move_duration > ANIMATION_RESET_THRESHOLD_SECONDS;
        if x_changed {
            self.center_x
                .retarget(target_center.x, move_duration, reset_position_velocity);
        }
        if y_changed {
            self.center_y
                .retarget(target_center.y, move_duration, reset_position_velocity);
        }
        if width_changed {
            self.width.retarget(geometry.width, move_duration, true);
        }
        if height_changed {
            self.height.retarget(geometry.height, move_duration, true);
        }
    }

    fn advance(&mut self, elapsed_seconds: f32) -> bool {
        let x_active = self.center_x.update(elapsed_seconds);
        let y_active = self.center_y.update(elapsed_seconds);
        let width_active = self.width.update(elapsed_seconds);
        let height_active = self.height.update(elapsed_seconds);
        x_active || y_active || width_active || height_active
    }

    fn is_active(self) -> bool {
        self.center_x.is_active()
            || self.center_y.is_active()
            || self.width.is_active()
            || self.height.is_active()
    }

    fn constrain(&mut self, viewport: CursorViewport, occluders: &Occluders) {
        let scale_factor = viewport.scale_factor;
        let visible_device = DeviceRect::from_edges(viewport.visible_bounds, scale_factor);
        constrain_axis_to_viewport(
            &mut self.center_x,
            self.width.current,
            self.width.target,
            visible_device.left,
            visible_device.right,
            scale_factor,
        );
        constrain_axis_to_viewport(
            &mut self.center_y,
            self.height.current,
            self.height.target,
            visible_device.top,
            visible_device.bottom,
            scale_factor,
        );
        self.constrain_to_occluders(occluders, scale_factor);
    }

    fn geometry_with_axis(self, vertical: bool, center: f32) -> CursorGeometry {
        let (center_x, center_y) = if vertical {
            (self.center_x.current, center)
        } else {
            (center, self.center_y.current)
        };
        CursorGeometry {
            origin: AnimationPoint {
                x: center_x - self.width.current / 2.0,
                y: center_y - self.height.current / 2.0,
            },
            width: self.width.current,
            height: self.height.current,
        }
    }

    fn solve_axis_exit(
        &self,
        occluders: &Occluders,
        vertical: bool,
        target_visible: DeviceRect,
        scale_factor: f32,
    ) -> Option<(f32, bool)> {
        let (axis, current_size) = if vertical {
            (self.center_y, self.height.current)
        } else {
            (self.center_x, self.width.current)
        };
        if (axis.target - axis.current).abs() <= GEOMETRY_EPSILON {
            return None;
        }
        let current_size_device = snap_device_pixel(current_size, scale_factor).max(1.0);
        let moving_forward = axis.target > axis.current;
        let mut position = axis.current;

        for _ in 0..=occluders.rects.len() {
            let rect = DeviceRect::from_geometry(
                self.geometry_with_axis(vertical, position),
                scale_factor,
            )
            .intersect(occluders.visible_device);
            if rect.is_empty() {
                return None;
            }
            if !occluders.is_more_than_half_covered(rect) {
                return ((position - axis.current).abs() > f32::EPSILON)
                    .then_some((position, true));
            }
            let Some(edge) =
                occluders.next_exit_edge(rect, target_visible, vertical, moving_forward)
            else {
                break;
            };
            let next_position = if moving_forward {
                (edge / scale_factor + current_size / 2.0).clamp(position, axis.target)
            } else {
                ((edge - current_size_device) / scale_factor + current_size / 2.0)
                    .clamp(axis.target, position)
            };
            if (next_position - position).abs() <= f32::EPSILON {
                break;
            }
            position = next_position;
        }

        ((position - axis.current).abs() > f32::EPSILON).then_some((position, false))
    }

    fn constrain_to_occluders(&mut self, occluders: &Occluders, scale_factor: f32) {
        if occluders.is_empty() {
            return;
        }

        let visible_device = occluders.visible_device;
        let mut target_visible: Option<DeviceRect> = None;

        for _ in 0..=occluders.rects.len() {
            let current_visible = DeviceRect::from_geometry(self.current_geometry(), scale_factor)
                .intersect(visible_device);
            if current_visible.is_empty() || !occluders.is_more_than_half_covered(current_visible) {
                return;
            }
            let target = match target_visible {
                Some(target) => target,
                None => {
                    let target = DeviceRect::from_geometry(self.target_geometry(), scale_factor)
                        .intersect(visible_device);
                    if target.is_empty() || occluders.is_fully_covered(target) {
                        return;
                    }
                    *target_visible.insert(target)
                }
            };

            let vertical = self.solve_axis_exit(occluders, true, target, scale_factor);
            let horizontal = self.solve_axis_exit(occluders, false, target, scale_factor);
            let pick_smaller_fraction = |y_position: f32, x_position: f32| {
                let y_step = (y_position - self.center_y.current).abs();
                let x_step = (x_position - self.center_x.current).abs();
                let y_fraction = y_step / (self.center_y.target - self.center_y.current).abs();
                let x_fraction = x_step / (self.center_x.target - self.center_x.current).abs();
                if x_fraction < y_fraction || (x_fraction == y_fraction && x_step < y_step) {
                    (false, x_position)
                } else {
                    (true, y_position)
                }
            };
            let chosen = match (vertical, horizontal) {
                (Some((y, true)), Some((x, true))) => Some((pick_smaller_fraction(y, x), true)),
                (Some((y, true)), _) => Some(((true, y), true)),
                (_, Some((x, true))) => Some(((false, x), true)),
                (Some((y, false)), Some((x, false))) => Some((pick_smaller_fraction(y, x), false)),
                (Some((y, false)), None) => Some(((true, y), false)),
                (None, Some((x, false))) => Some(((false, x), false)),
                (None, None) => None,
            };
            let Some(((is_vertical, new_center), cleared)) = chosen else {
                return;
            };
            if is_vertical {
                self.center_y.set_current(new_center);
            } else {
                self.center_x.set_current(new_center);
            }
            if cleared {
                return;
            }
        }
    }
}

fn constrain_axis_to_viewport(
    axis: &mut AxisSpring,
    current_size: f32,
    target_size: f32,
    visible_min: f32,
    visible_max: f32,
    scale_factor: f32,
) {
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
        target_origin
            .min(target_end - current_size_dev)
            .max(visible_min + 1.0 - current_size_dev)
    };
    let mut max_origin = if target_end <= visible_max {
        visible_max - current_size_dev
    } else {
        (target_end - current_size_dev)
            .max(target_origin)
            .min(visible_max - 1.0)
    };

    if min_origin > max_origin {
        min_origin = visible_min + 1.0 - current_size_dev;
        max_origin = visible_max - 1.0;
    }

    let clamped_origin = current_origin.clamp(min_origin, max_origin);
    if clamped_origin == current_origin {
        return;
    }

    let desired_center = clamped_origin / scale_factor + current_size / 2.0;
    let monotonic_center =
        desired_center.clamp(axis.current.min(axis.target), axis.current.max(axis.target));
    let monotonic_origin = snap_device_pixel(monotonic_center - current_size / 2.0, scale_factor);
    let new_center =
        if monotonic_origin + current_size_dev > visible_min && monotonic_origin < visible_max {
            monotonic_center
        } else {
            desired_center
        };
    if (new_center - axis.current).abs() > f32::EPSILON {
        axis.set_current(new_center);
    }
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

    fn constrain(&mut self, viewport: CursorViewport, occluders: &Occluders) {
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
        occluders: &Occluders,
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
        occluders: &Occluders,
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

        let retargeted = logical_position_changed && geometry_changed;
        if retargeted || self.active {
            let elapsed = if self.active {
                self.elapsed_since_last_frame(now)
            } else {
                Duration::ZERO
            };
            if retargeted {
                self.mode.retarget(target_geometry);
            }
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

    fn advance(&mut self, elapsed: Duration, viewport: CursorViewport, occluders: &Occluders) {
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
            self.update(
                logical_position,
                target_bounds,
                viewport,
                &Occluders::default(),
                true,
                now,
            )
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

        let no_occluders = Occluders::default();

        for (selection_id, x) in [(1, 0.0), (2, 40.0)] {
            assert!(
                states
                    .update(
                        selection_id,
                        logical_position(0, selection_id as u32),
                        bounds(x, 0.0),
                        viewport(0.0),
                        &no_occluders,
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
                        &no_occluders,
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
            &no_occluders,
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

        let no_occluders = Occluders::default();

        states.reconcile_newest_selection(Some(1));
        assert!(
            states
                .update(
                    1,
                    logical_position(0, 0),
                    bounds(0.0, 0.0),
                    viewport(0.0),
                    &no_occluders,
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
                    &no_occluders,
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
        let no_occluders = Occluders::default();

        states.reconcile_newest_selection(Some(1));
        states.update(
            1,
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            &no_occluders,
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
                    &no_occluders,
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
        let no_occluders = Occluders::default();

        states.reconcile_newest_selection(Some(1));
        states.update(
            1,
            logical_position(0, 0),
            bounds(0.0, 0.0),
            viewport(0.0),
            &no_occluders,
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
                    &no_occluders,
                    true,
                    now,
                )
                .is_some()
        );
    }

    fn rectangle(x: f32, y: f32, width: f32, height: f32) -> Bounds<Pixels> {
        Bounds::new(point(px(x), px(y)), size(px(width), px(height)))
    }

    struct NoTrailHarness {
        state: CursorAnimationState,
        viewport: CursorViewport,
        now: Instant,
        logical_position: LogicalCursorPosition,
        target: Bounds<Pixels>,
        occluders: Vec<Bounds<Pixels>>,
    }

    impl NoTrailHarness {
        fn new(
            viewport_size: (f32, f32),
            line_height: f32,
            scale_factor: f32,
            start_position: LogicalCursorPosition,
            start_bounds: Bounds<Pixels>,
        ) -> Self {
            let text_bounds = rectangle(0.0, 0.0, viewport_size.0, viewport_size.1);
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
                    .update(
                        start_position,
                        start_bounds,
                        viewport,
                        &Occluders::default(),
                        false,
                        now,
                    )
                    .is_none()
            );
            Self {
                state,
                viewport,
                now,
                logical_position: start_position,
                target: start_bounds,
                occluders: Vec::new(),
            }
        }

        fn set_scroll(&mut self, scroll_x: f64, scroll_y: f64) {
            self.viewport.scroll_pixel_position = point(scroll_x, scroll_y);
            self.viewport.scroll_position = point(
                scroll_x / f64::from(self.viewport.em_advance),
                scroll_y / f64::from(self.viewport.line_height),
            );
        }

        fn move_to(
            &mut self,
            logical_position: LogicalCursorPosition,
            target: Bounds<Pixels>,
            elapsed_millis: u64,
        ) -> Option<Bounds<Pixels>> {
            self.now += Duration::from_millis(elapsed_millis);
            self.logical_position = logical_position;
            self.target = target;
            let prepared = Occluders::new(
                self.viewport.visible_bounds,
                &self.occluders,
                self.viewport.scale_factor,
            );
            self.state
                .update(
                    logical_position,
                    target,
                    self.viewport,
                    &prepared,
                    false,
                    self.now,
                )
                .map(|cursor| match cursor {
                    AnimatedCursor::Rectangle(bounds) => bounds,
                    AnimatedCursor::Trail(_) => panic!("expected rectangle cursor"),
                })
        }

        fn tick(&mut self, elapsed_millis: u64) -> Option<Bounds<Pixels>> {
            self.move_to(self.logical_position, self.target, elapsed_millis)
        }

        fn assert_not_covered(&self, bounds: Bounds<Pixels>, context: &str) {
            let scale_factor = self.viewport.scale_factor;
            let visible_device = DeviceRect::from_edges(self.viewport.visible_bounds, scale_factor);
            let occluder_rects: Vec<DeviceRect> = self
                .occluders
                .iter()
                .map(|occluder| {
                    DeviceRect::from_bounds(*occluder, scale_factor).intersect(visible_device)
                })
                .filter(|rect| !rect.is_empty())
                .collect();
            let count_exposed = |rect: DeviceRect| -> (usize, usize) {
                let clipped = rect.intersect(visible_device);
                if clipped.is_empty() {
                    return (0, 0);
                }
                let total = ((clipped.right - clipped.left) * (clipped.bottom - clipped.top))
                    .round() as usize;
                let mut exposed = 0;
                for pixel_y in clipped.top as i32..clipped.bottom as i32 {
                    let sample_y = pixel_y as f32 + 0.5;
                    for pixel_x in clipped.left as i32..clipped.right as i32 {
                        let sample_x = pixel_x as f32 + 0.5;
                        if !occluder_rects.iter().any(|occluder| {
                            sample_x >= occluder.left
                                && sample_x <= occluder.right
                                && sample_y >= occluder.top
                                && sample_y <= occluder.bottom
                        }) {
                            exposed += 1;
                        }
                    }
                }
                (exposed, total)
            };

            let device_bounds = DeviceRect::from_bounds(bounds, scale_factor);
            let (exposed, total) = count_exposed(device_bounds);
            assert!(
                total > 0,
                "{context}: cursor {device_bounds:?} outside visible bounds {visible_device:?}"
            );
            let (target_exposed, target_total) =
                count_exposed(DeviceRect::from_bounds(self.target, scale_factor));
            if target_total > 0 && target_exposed * 2 >= target_total {
                assert!(
                    exposed * 2 >= total,
                    "{context}: cursor {device_bounds:?} mostly hidden ({exposed}/{total} px exposed) behind {occluder_rects:?}"
                );
            } else {
                assert!(
                    exposed > 0,
                    "{context}: visible cursor {device_bounds:?} covered by {occluder_rects:?}"
                );
            }
        }
    }

    #[test]
    fn no_trail_glides_rigidly_and_handles_width_changes() {
        // Long jump ignores max_trail_distance and preserves exact bar size monotonically.
        let mut harness = NoTrailHarness::new(
            (3800.0, 600.0),
            8.0,
            1.0,
            logical_position(0, 0),
            rectangle(4.0, 0.0, 2.0, 8.0),
        );
        let first_frame = harness
            .move_to(
                logical_position(0, 100),
                rectangle(2404.0, 0.0, 2.0, 8.0),
                0,
            )
            .expect("long jump should animate");
        assert_eq!(first_frame, rectangle(4.0, 0.0, 2.0, 8.0));
        let mut previous_x = first_frame.origin.x;
        let mut saw_tick = false;
        for _ in 0..30 {
            if let Some(frame) = harness.tick(16) {
                saw_tick = true;
                assert_eq!(frame.size, size(px(2.0), px(8.0)));
                assert!(frame.origin.x >= previous_x && frame.right() <= px(3800.0));
                previous_x = frame.origin.x;
            }
        }
        assert!(saw_tick && previous_x > first_frame.origin.x);
        assert!(!harness.state.active);

        // Width change (8 -> 16) on horizontal jump never inverts.
        let mut harness = NoTrailHarness::new(
            (800.0, 600.0),
            20.0,
            1.0,
            logical_position(0, 0),
            bounds_with_width(0.0, 0.0, 8.0),
        );
        harness
            .move_to(
                logical_position(0, 16),
                bounds_with_width(128.0, 0.0, 16.0),
                0,
            )
            .expect("should animate");
        let mut saw_tick = false;
        for _ in 0..10 {
            if let Some(frame) = harness.tick(16) {
                saw_tick = true;
                assert!(
                    frame.size.width >= px(8.0) - px(GEOMETRY_EPSILON)
                        && frame.size.width <= px(16.0) + px(GEOMETRY_EPSILON)
                );
            }
        }
        assert!(saw_tick);

        // Size retargeting (both reversing direction and continuing toward a closer target)
        // approaches the new size monotonically without overshooting or undershooting.
        for (start, mid, final_size, retarget_ms, test_height) in [
            (8.0_f32, 16.0, 8.0, 16_u64, false),
            (32.0, 8.0, 16.0, 32, false),
            (32.0, 8.0, 16.0, 28, false),
            (8.0, 32.0, 24.0, 28, false),
            (32.0, 8.0, 16.0, 28, true),
        ] {
            let make_rect = |x: f32, dimension: f32| {
                if test_height {
                    rectangle(x, 0.0, 8.0, dimension)
                } else {
                    bounds_with_width(x, 0.0, dimension)
                }
            };
            let measure = |bounds: Bounds<Pixels>| {
                if test_height {
                    bounds.size.height
                } else {
                    bounds.size.width
                }
            };
            let mut harness = NoTrailHarness::new(
                (800.0, 600.0),
                20.0,
                1.0,
                logical_position(0, 0),
                make_rect(0.0, start),
            );
            harness
                .move_to(logical_position(0, 1), make_rect(32.0, mid), 0)
                .expect("should animate");
            let mut previous = measure(harness.tick(retarget_ms).unwrap());
            harness
                .move_to(logical_position(0, 2), make_rect(40.0, final_size), 0)
                .expect("should animate");
            let growing = px(final_size) >= previous;
            let (min_bound, max_bound) = if growing {
                (previous, px(final_size))
            } else {
                (px(final_size), previous)
            };
            let mut saw_tick = false;
            for _ in 0..10 {
                if let Some(frame) = harness.tick(16) {
                    saw_tick = true;
                    let current = measure(frame);
                    let monotonic = if growing {
                        current >= previous - px(GEOMETRY_EPSILON)
                    } else {
                        current <= previous + px(GEOMETRY_EPSILON)
                    };
                    assert!(
                        monotonic
                            && current >= min_bound - px(GEOMETRY_EPSILON)
                            && current <= max_bound + px(GEOMETRY_EPSILON),
                        "size overshot ({start} -> {mid} -> {final_size} at {retarget_ms}ms, height={test_height}): prev={previous:?}, cur={current:?}"
                    );
                    previous = current;
                }
            }
            assert!(saw_tick);
        }
    }

    #[test]
    fn no_trail_retargeting_one_axis_preserves_other_axis_trajectory() {
        let mut baseline = NoTrailHarness::new(
            (800.0, 800.0),
            23.0,
            1.0,
            logical_position(0, 2),
            rectangle(16.0, 0.0, 2.0, 23.0),
        );
        baseline
            .move_to(
                logical_position(26, 2),
                rectangle(16.0, 598.0, 2.0, 23.0),
                0,
            )
            .expect("should animate");
        let baseline_y_positions = [
            baseline.tick(33).unwrap().origin.y,
            baseline.tick(33).unwrap().origin.y,
            baseline.tick(33).unwrap().origin.y,
        ];

        for horizontal_offset in [16.0_f32, 17.0, 200.0] {
            for single_call_elapsed in [false, true] {
                let mut harness = NoTrailHarness::new(
                    (800.0, 800.0),
                    23.0,
                    1.0,
                    logical_position(0, 2),
                    rectangle(16.0, 0.0, 2.0, 23.0),
                );
                harness
                    .move_to(
                        logical_position(26, 2),
                        rectangle(16.0, 598.0, 2.0, 23.0),
                        0,
                    )
                    .expect("should animate");
                if single_call_elapsed {
                    let retargeted = harness
                        .move_to(
                            logical_position(26, 4),
                            rectangle(16.0 + horizontal_offset, 598.0, 2.0, 23.0),
                            33,
                        )
                        .expect("should animate");
                    assert_eq!(
                        retargeted.origin.y, baseline_y_positions[0],
                        "single-call retarget horizontal_offset={horizontal_offset}"
                    );
                } else {
                    assert_eq!(harness.tick(33).unwrap().origin.y, baseline_y_positions[0]);
                    harness
                        .move_to(
                            logical_position(26, 4),
                            rectangle(16.0 + horizontal_offset, 598.0, 2.0, 23.0),
                            0,
                        )
                        .expect("should animate");
                }
                assert_eq!(
                    harness.tick(33).unwrap().origin.y,
                    baseline_y_positions[1],
                    "horizontal_offset={horizontal_offset} single_call={single_call_elapsed}"
                );
                assert_eq!(
                    harness.tick(33).unwrap().origin.y,
                    baseline_y_positions[2],
                    "horizontal_offset={horizontal_offset} single_call={single_call_elapsed}"
                );
            }
        }

        // Symmetric case: retargeting Y mid-flight preserves an active short-duration X trajectory.
        let mut x_baseline = NoTrailHarness::new(
            (800.0, 800.0),
            23.0,
            1.0,
            logical_position(0, 2),
            rectangle(16.0, 0.0, 2.0, 23.0),
        );
        x_baseline
            .move_to(logical_position(0, 8), rectangle(64.0, 0.0, 2.0, 23.0), 0)
            .expect("should animate");
        let baseline_x_positions = [
            x_baseline.tick(16).unwrap().origin.x,
            x_baseline.tick(16).unwrap().origin.x,
        ];

        for vertical_offset in [23.0_f32, 598.0] {
            let mut harness = NoTrailHarness::new(
                (800.0, 800.0),
                23.0,
                1.0,
                logical_position(0, 2),
                rectangle(16.0, 0.0, 2.0, 23.0),
            );
            harness
                .move_to(logical_position(0, 8), rectangle(64.0, 0.0, 2.0, 23.0), 0)
                .expect("should animate");
            let retargeted = harness
                .move_to(
                    logical_position(26, 8),
                    rectangle(64.0, vertical_offset, 2.0, 23.0),
                    16,
                )
                .expect("should animate");
            assert_eq!(
                retargeted.origin.x, baseline_x_positions[0],
                "vertical_offset={vertical_offset}"
            );
            assert_eq!(
                harness.tick(16).unwrap().origin.x,
                baseline_x_positions[1],
                "vertical_offset={vertical_offset}"
            );
        }
    }

    #[test]
    fn no_trail_viewport_constraints_preserve_visibility_and_partial_targets() {
        // Scroll-only translation during active animation stays visible and settles when clamped.
        let mut harness = NoTrailHarness::new(
            (800.0, 600.0),
            20.0,
            1.0,
            logical_position(0, 0),
            bounds(0.0, 0.0),
        );
        harness.set_scroll(0.0, 40.0);
        harness
            .move_to(logical_position(29, 0), bounds(0.0, 540.0), 0)
            .expect("should animate");
        for _ in 0..3 {
            harness.tick(16);
        }
        harness.set_scroll(0.0, 520.0);
        let frame = harness
            .move_to(logical_position(29, 0), bounds(0.0, 60.0), 16)
            .expect("should remain active");
        harness.assert_not_covered(frame, "scroll-only ScrollCursorTop");
        harness.set_scroll(0.0, 580.0);
        assert!(
            harness
                .move_to(logical_position(29, 0), bounds(0.0, 0.0), 16)
                .is_none()
        );

        // Post-advance velocity throw is also clamped into viewport.
        let mut harness = NoTrailHarness::new(
            (800.0, 600.0),
            20.0,
            1.0,
            logical_position(0, 14),
            bounds_with_width(119.0, 0.0, 8.5),
        );
        harness.move_to(logical_position(0, 7), bounds_with_width(59.5, 0.0, 8.5), 0);
        harness.move_to(logical_position(0, 0), bounds_with_width(0.0, 0.0, 8.5), 16);
        harness.move_to(
            logical_position(0, 8),
            bounds_with_width(70.98, 0.0, 8.5),
            2,
        );
        harness.set_scroll(70.0, 0.0);
        let frame = harness
            .move_to(
                logical_position(0, 8),
                bounds_with_width(0.98, 0.0, 8.5),
                16,
            )
            .expect("should remain active");
        harness.assert_not_covered(frame, "post-advance velocity throw");

        // Partially visible target: equal-width cursor is not shifted; narrower-to-wider overlaps.
        let mut equal_width = NoTrailHarness::new(
            (800.0, 600.0),
            20.0,
            1.0,
            logical_position(0, 0),
            bounds_with_width(-4.0, 0.0, 8.0),
        );
        assert_eq!(
            equal_width
                .move_to(
                    logical_position(1, 0),
                    bounds_with_width(-4.0, 20.0, 8.0),
                    0
                )
                .expect("should animate")
                .origin
                .x,
            px(-4.0)
        );
        let mut widening = NoTrailHarness::new(
            (800.0, 600.0),
            20.0,
            1.0,
            logical_position(0, 0),
            bounds_with_width(-12.0, 0.0, 8.0),
        );
        let frame = widening
            .move_to(
                logical_position(1, 0),
                bounds_with_width(-12.0, 20.0, 16.0),
                0,
            )
            .expect("should animate");
        widening.assert_not_covered(frame, "narrower-to-wider partially visible");

        // Wider-to-narrower cursors near either viewport edge stay visible without jumping
        // backwards away from or past the destination center.
        for (start, target) in [
            (
                bounds_with_width(-2.0, 0.0, 16.0),
                bounds_with_width(0.0, 20.0, 8.0),
            ),
            (
                bounds_with_width(786.0, 0.0, 16.0),
                bounds_with_width(792.0, 20.0, 8.0),
            ),
            (
                bounds_with_width(-10.0, 0.0, 16.0),
                bounds_with_width(-4.0, 20.0, 8.0),
            ),
            (
                bounds_with_width(794.0, 0.0, 16.0),
                bounds_with_width(796.0, 20.0, 8.0),
            ),
            (
                bounds_with_width(-10.0, 0.0, 16.0),
                bounds_with_width(-6.0, 20.0, 8.0),
            ),
            (
                bounds_with_width(-100.0, 0.0, 16.0),
                bounds_with_width(0.0, 20.0, 8.0),
            ),
        ] {
            let mut narrowing =
                NoTrailHarness::new((800.0, 600.0), 20.0, 1.0, logical_position(0, 0), start);
            let start_center = start.center().x;
            let target_center = target.center().x;
            let moving_right = target_center >= start_center;
            let (min_center, max_center) = if moving_right {
                (start_center, target_center)
            } else {
                (target_center, start_center)
            };
            let first = narrowing
                .move_to(logical_position(1, 0), target, 0)
                .expect("should animate");
            let mut previous_center = first.center().x;
            assert!(
                previous_center >= min_center - px(GEOMETRY_EPSILON)
                    && previous_center <= max_center + px(GEOMETRY_EPSILON),
                "frame 0 moved outside [{min_center:?}, {max_center:?}]: got {previous_center:?} ({start:?} -> {target:?})"
            );
            narrowing.assert_not_covered(first, "narrowing near edge frame 0");
            let mut saw_tick = false;
            for step in 1..15 {
                if let Some(frame) = narrowing.tick(16) {
                    saw_tick = true;
                    let current_center = frame.center().x;
                    let monotonic = if moving_right {
                        current_center >= previous_center - px(GEOMETRY_EPSILON)
                    } else {
                        current_center <= previous_center + px(GEOMETRY_EPSILON)
                    };
                    assert!(
                        monotonic
                            && current_center >= min_center - px(GEOMETRY_EPSILON)
                            && current_center <= max_center + px(GEOMETRY_EPSILON),
                        "step {step} moved backwards ({start:?} -> {target:?}): prev={previous_center:?}, cur={current_center:?}"
                    );
                    narrowing.assert_not_covered(frame, &format!("narrowing step {step}"));
                    previous_center = current_center;
                }
            }
            assert!(saw_tick, "expected post-move animation ticks");
        }

        // Relaxing dynamic edge insets (minimap/scrollbars) does not snap an active animation.
        for (start, target, inset_bounds, full_bounds) in [
            (
                rectangle(1604.0, 0.0, 2.0, 20.0),
                rectangle(500.0, 0.0, 2.0, 20.0),
                rectangle(0.0, 0.0, 510.0, 600.0),
                rectangle(0.0, 0.0, 600.0, 600.0),
            ),
            (
                rectangle(0.0, 156.0, 2.0, 6.0),
                rectangle(0.0, 138.0, 2.0, 6.0),
                rectangle(0.0, 0.0, 600.0, 147.0),
                rectangle(0.0, 0.0, 600.0, 162.0),
            ),
        ] {
            let mut harness = NoTrailHarness::new(
                (
                    f32::from(full_bounds.size.width),
                    f32::from(full_bounds.size.height),
                ),
                f32::from(start.size.height),
                1.0,
                logical_position(0, 100),
                start,
            );
            harness.viewport.visible_bounds = inset_bounds;
            let first_frame = harness
                .move_to(logical_position(0, 10), target, 0)
                .expect("should animate");
            harness.assert_not_covered(first_frame, "inset frame 0");
            harness.viewport.visible_bounds = full_bounds;
            let next_frame = harness.tick(16).expect("removing inset should not snap");
            harness.assert_not_covered(next_frame, "after inset removed");
        }
    }

    #[test]
    fn no_trail_occluders_merge_handle_clipped_edges_and_diagonal_escapes() {
        // Stacked adjacent occluders (even in unsorted input order) merge into one covering band
        // both vertically and horizontally.
        let mut stacked = NoTrailHarness::new(
            (800.0, 400.0),
            20.0,
            1.0,
            logical_position(0, 0),
            bounds(10.0, 0.0),
        );
        stacked.occluders = vec![
            rectangle(0.0, 60.0, 800.0, 40.0),
            rectangle(0.0, 20.0, 800.0, 40.0),
        ];
        stacked
            .move_to(logical_position(6, 0), bounds(10.0, 120.0), 0)
            .expect("should animate");
        let mut saw_tick = false;
        for step in 1..15 {
            if let Some(frame) = stacked.tick(16) {
                saw_tick = true;
                stacked.assert_not_covered(frame, &format!("stacked step {step}"));
            }
        }
        assert!(saw_tick);

        let mut horizontal_stacked = NoTrailHarness::new(
            (800.0, 400.0),
            20.0,
            1.0,
            logical_position(0, 0),
            rectangle(100.0, 50.0, 8.0, 20.0),
        );
        horizontal_stacked.occluders = vec![
            rectangle(160.0, 0.0, 40.0, 300.0),
            rectangle(120.0, 0.0, 40.0, 300.0),
        ];
        horizontal_stacked
            .move_to(
                logical_position(0, 15),
                rectangle(220.0, 50.0, 8.0, 20.0),
                0,
            )
            .expect("should animate");
        let mut saw_tick = false;
        for step in 1..15 {
            if let Some(frame) = horizontal_stacked.tick(16) {
                saw_tick = true;
                horizontal_stacked
                    .assert_not_covered(frame, &format!("horizontal stacked step {step}"));
            }
        }
        assert!(saw_tick);

        // Clipped right/bottom viewport edge combined with an occluder at 1.2x stays visible.
        let mut right_clipped = NoTrailHarness::new(
            (400.0, 300.0),
            23.0,
            1.2,
            logical_position(0, 0),
            rectangle(396.0, 67.0, 16.0, 23.0),
        );
        right_clipped.viewport.visible_bounds = rectangle(40.0, 42.0, 360.0, 258.0);
        right_clipped.occluders = vec![rectangle(0.0, 100.0, 400.0, 80.0)];
        right_clipped
            .move_to(
                logical_position(8, 0),
                rectangle(387.0, 200.0, 16.0, 23.0),
                0,
            )
            .expect("should animate");
        let mut saw_tick = false;
        for step in 1..15 {
            if let Some(frame) = right_clipped.tick(16) {
                saw_tick = true;
                right_clipped.assert_not_covered(frame, &format!("right clipped step {step}"));
            }
        }
        assert!(saw_tick);

        let mut bottom_clipped = NoTrailHarness::new(
            (400.0, 300.0),
            23.0,
            1.2,
            logical_position(14, 0),
            rectangle(237.0, 334.0, 16.0, 23.0),
        );
        bottom_clipped.occluders = vec![rectangle(4.0, 266.0, 392.0, 35.0)];
        let first_frame = bottom_clipped
            .move_to(
                logical_position(12, 0),
                rectangle(388.0, 284.0, 8.0, 23.0),
                0,
            )
            .expect("should animate");
        bottom_clipped.assert_not_covered(first_frame, "bottom clipped frame 0");

        // Diagonal move across a partial-width occluder exits horizontally without snapping Y,
        // including when the target's bottom edge extends past the occluder's bottom edge.
        for (target_y, max_intermediate_y) in [(150.0_f32, 149.0_f32), (185.0, 180.0)] {
            let mut diagonal = NoTrailHarness::new(
                (400.0, 300.0),
                23.0,
                1.0,
                logical_position(6, 6),
                rectangle(50.0, 140.0, 8.0, 23.0),
            );
            diagonal.occluders = vec![rectangle(100.0, 100.0, 100.0, 100.0)];
            diagonal
                .move_to(
                    logical_position(6, 30),
                    rectangle(250.0, target_y, 8.0, 23.0),
                    0,
                )
                .expect("should animate");
            let next_frame = diagonal.tick(33).expect("should animate");
            diagonal.assert_not_covered(next_frame, "diagonal partial occluder");
            assert!(
                next_frame.origin.y < px(max_intermediate_y),
                "vertical axis should not snap to target y={target_y}, got {:?}",
                next_frame.origin.y
            );
        }

        // Diagonal moves across stacked 1-row inline Near blocks escape horizontally without
        // walking Y through every stacked block to the vertical destination.
        for (start_row, start_y, target_row, target_y, max_or_min_y, moving_down) in [
            (0_u32, 0.0_f32, 10_u32, 200.0_f32, 150.0_f32, true),
            (11, 220.0, 1, 20.0, 70.0, false),
        ] {
            let mut stacked_inline = NoTrailHarness::new(
                (1000.0, 620.0),
                20.0,
                1.0,
                logical_position(start_row, 50),
                rectangle(380.0, start_y, 2.0, 20.0),
            );
            stacked_inline.occluders = (1..=10)
                .map(|row| {
                    let left = if row % 2 == 1 { 70.0 } else { 78.0 };
                    rectangle(left, row as f32 * 20.0, 500.0, 20.0)
                })
                .collect();
            stacked_inline
                .move_to(
                    logical_position(target_row, 1),
                    rectangle(40.0, target_y, 2.0, 20.0),
                    0,
                )
                .expect("should animate");
            let mut saw_intermediate_y = false;
            for step in 1..15 {
                if let Some(frame) = stacked_inline.tick(30) {
                    stacked_inline
                        .assert_not_covered(frame, &format!("stacked inline step {step}"));
                    if step == 1 {
                        let preserved_y = if moving_down {
                            frame.origin.y < px(max_or_min_y)
                        } else {
                            frame.origin.y > px(max_or_min_y)
                        };
                        assert!(
                            preserved_y,
                            "vertical axis snapped through stacked inline blocks (moving_down={moving_down}): got {:?}",
                            frame.origin.y
                        );
                        saw_intermediate_y = true;
                    }
                }
            }
            assert!(saw_intermediate_y);
        }

        // L-shaped occluder corner where neither single axis clears alone escapes past the
        // corner on both axes without jumping all the way to the destination.
        let mut corner_trap = NoTrailHarness::new(
            (400.0, 400.0),
            20.0,
            1.0,
            logical_position(2, 6),
            rectangle(50.0, 50.0, 8.0, 20.0),
        );
        corner_trap.occluders = vec![
            rectangle(100.0, 0.0, 100.0, 300.0),
            rectangle(0.0, 100.0, 300.0, 100.0),
        ];
        corner_trap
            .move_to(
                logical_position(12, 30),
                rectangle(250.0, 250.0, 8.0, 20.0),
                0,
            )
            .expect("should animate");
        let mut saw_corner_escape = false;
        for step in 1..15 {
            if let Some(frame) = corner_trap.tick(30) {
                corner_trap.assert_not_covered(frame, &format!("corner trap step {step}"));
                if frame.origin.x >= px(200.0)
                    && frame.origin.y >= px(200.0)
                    && frame.origin.x < px(245.0)
                    && frame.origin.y < px(245.0)
                {
                    saw_corner_escape = true;
                }
            }
        }
        assert!(saw_corner_escape);

        // A block cursor protruding 1px past an occluder's right edge still exits vertically.
        let mut partial_cross = NoTrailHarness::new(
            (985.0, 600.0),
            23.0,
            1.0,
            logical_position(0, 120),
            rectangle(974.0, 46.0, 8.0, 23.0),
        );
        partial_cross.occluders = (0..8)
            .map(|index| rectangle(4.0, (index * 3) as f32 * 23.0 + 4.0, 977.0, 38.0))
            .collect();
        for step in 1..8 {
            let frame = partial_cross
                .move_to(
                    logical_position(step * 3 + 2, 120),
                    rectangle(974.0, (step * 3 + 2) as f32 * 23.0, 8.0, 23.0),
                    33,
                )
                .expect("should animate");
            partial_cross.assert_not_covered(frame, &format!("partial cross step {step}"));
        }

        // Split coverage across two disjoint occluders separated by a small gap (4px header +
        // custom block gap, or 8px gap between adjacent folded headers) exits past the gap.
        let mut header_and_block = NoTrailHarness::new(
            (800.0, 600.0),
            23.0,
            1.0,
            logical_position(1, 0),
            rectangle(50.0, 23.0, 2.0, 23.0),
        );
        header_and_block.occluders = vec![
            rectangle(4.0, 50.0, 792.0, 38.0),
            rectangle(0.0, 92.0, 800.0, 115.0),
        ];
        header_and_block
            .move_to(
                logical_position(11, 0),
                rectangle(50.0, 253.0, 2.0, 23.0),
                0,
            )
            .expect("should animate");
        let mut saw_tick = false;
        for step in 1..15 {
            if let Some(frame) = header_and_block.tick(30) {
                saw_tick = true;
                header_and_block
                    .assert_not_covered(frame, &format!("header + block gap step {step}"));
            }
        }
        assert!(saw_tick);

        for scale in [1.0_f32, 1.25, 1.75, 2.0] {
            let mut folded_gap = NoTrailHarness::new(
                (1000.0, 120.0 * 23.0),
                23.0,
                scale,
                logical_position(2, 0),
                rectangle(50.0, 46.0, 2.0, 23.0),
            );
            let mut text_rows = Vec::new();
            let mut row = 0_u32;
            for _ in 0..10 {
                folded_gap
                    .occluders
                    .push(rectangle(4.0, row as f32 * 23.0 + 4.0, 992.0, 38.0));
                text_rows.push(row + 2);
                for folded in 0..3 {
                    let folded_row = row + 3 + folded * 2;
                    folded_gap.occluders.push(rectangle(
                        4.0,
                        folded_row as f32 * 23.0 + 4.0,
                        992.0,
                        38.0,
                    ));
                }
                row += 9;
            }
            for (step, &target_row) in text_rows.iter().enumerate().skip(1) {
                let frame = folded_gap
                    .move_to(
                        logical_position(target_row, 0),
                        rectangle(50.0, target_row as f32 * 23.0, 2.0, 23.0),
                        33,
                    )
                    .expect("should animate");
                folded_gap
                    .assert_not_covered(frame, &format!("folded gap scale={scale} step={step}"));
            }
        }

        // Exiting a covering band moves the full cursor past the band in all 4 directions
        // when more than half of the moving cursor is covered, without moving at <= 50% coverage.
        for (start, target, occluder, expected_origin) in [
            (
                rectangle(50.0, 110.0, 2.0, 23.0),
                rectangle(50.0, 220.0, 2.0, 23.0),
                rectangle(0.0, 100.0, 400.0, 50.0),
                point(px(50.0), px(150.0)),
            ),
            (
                rectangle(50.0, 89.0, 2.0, 23.0),
                rectangle(50.0, 220.0, 2.0, 23.0),
                rectangle(0.0, 100.0, 400.0, 50.0),
                point(px(50.0), px(150.0)),
            ),
            (
                rectangle(50.0, 88.0, 2.0, 23.0),
                rectangle(50.0, 220.0, 2.0, 23.0),
                rectangle(0.0, 100.0, 400.0, 50.0),
                point(px(50.0), px(88.0)),
            ),
            (
                rectangle(50.0, 110.0, 2.0, 23.0),
                rectangle(50.0, 20.0, 2.0, 23.0),
                rectangle(0.0, 100.0, 400.0, 50.0),
                point(px(50.0), px(77.0)),
            ),
            (
                rectangle(50.0, 138.0, 2.0, 23.0),
                rectangle(50.0, 20.0, 2.0, 23.0),
                rectangle(0.0, 100.0, 400.0, 50.0),
                point(px(50.0), px(77.0)),
            ),
            (
                rectangle(110.0, 50.0, 8.0, 23.0),
                rectangle(240.0, 50.0, 8.0, 23.0),
                rectangle(100.0, 0.0, 50.0, 300.0),
                point(px(150.0), px(50.0)),
            ),
            (
                rectangle(97.0, 50.0, 8.0, 23.0),
                rectangle(240.0, 50.0, 8.0, 23.0),
                rectangle(100.0, 0.0, 50.0, 300.0),
                point(px(150.0), px(50.0)),
            ),
            (
                rectangle(96.0, 50.0, 8.0, 23.0),
                rectangle(240.0, 50.0, 8.0, 23.0),
                rectangle(100.0, 0.0, 50.0, 300.0),
                point(px(96.0), px(50.0)),
            ),
            (
                rectangle(110.0, 50.0, 8.0, 23.0),
                rectangle(20.0, 50.0, 8.0, 23.0),
                rectangle(100.0, 0.0, 50.0, 300.0),
                point(px(92.0), px(50.0)),
            ),
            (
                rectangle(145.0, 50.0, 8.0, 23.0),
                rectangle(20.0, 50.0, 8.0, 23.0),
                rectangle(100.0, 0.0, 50.0, 300.0),
                point(px(92.0), px(50.0)),
            ),
        ] {
            let mut full_exit =
                NoTrailHarness::new((400.0, 300.0), 23.0, 1.0, logical_position(0, 0), start);
            full_exit.occluders = vec![occluder];
            let frame = full_exit
                .move_to(logical_position(1, 1), target, 0)
                .expect("should animate");
            assert_eq!(frame.origin, expected_origin);
        }
    }

    #[test]
    fn toggling_trail_switches_animation_mode() {
        let now = Instant::now();
        let mut state = CursorAnimationState::default();
        let test_viewport = viewport(0.0);
        let no_occluders = Occluders::default();

        state.update(
            logical_position(0, 0),
            bounds(0.0, 0.0),
            test_viewport,
            &no_occluders,
            false,
            now,
        );
        assert!(matches!(
            state.update(
                logical_position(0, 10),
                bounds(100.0, 0.0),
                test_viewport,
                &no_occluders,
                false,
                now
            ),
            Some(AnimatedCursor::Rectangle(_))
        ));
        // Mid-animation toggles snap cleanly in both directions; idle toggle converts mode.
        assert!(
            state
                .update(
                    logical_position(0, 10),
                    bounds(100.0, 0.0),
                    test_viewport,
                    &no_occluders,
                    true,
                    now + Duration::from_millis(16),
                )
                .is_none()
        );
        assert!(matches!(
            state.update(
                logical_position(0, 20),
                bounds(200.0, 0.0),
                test_viewport,
                &no_occluders,
                true,
                now + Duration::from_millis(32),
            ),
            Some(AnimatedCursor::Trail(_))
        ));
        assert!(
            state
                .update(
                    logical_position(0, 20),
                    bounds(200.0, 0.0),
                    test_viewport,
                    &no_occluders,
                    false,
                    now + Duration::from_millis(48),
                )
                .is_none()
        );
        let Some(AnimatedCursor::Trail(corners)) = state.update(
            logical_position(0, 30),
            bounds(300.0, 0.0),
            test_viewport,
            &no_occluders,
            true,
            now + Duration::from_millis(64),
        ) else {
            panic!("expected trail animation after idle toggle");
        };
        assert_eq!(corners[0].x, px(200.0));
    }
}
