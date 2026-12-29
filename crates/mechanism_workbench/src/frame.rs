//! What the simulator shows at one moment, and how it is painted.

use engineering_workbench::{Extent, LiveFrame, Part, Scope, ValueSlider, Viewport, grid_step};
use gpui::{
    App, Bounds, Hsla, LineCap, LineJoin, PathBuilder, PathStyle, Pixels, Point, SharedString,
    Size, StrokeOptions, Window, fill, point, px, size,
};
use serde::Deserialize;
use ui::ActiveTheme as _;

use crate::motion_graph::ShownMotion;

/// The widths and radii of the symbols, in points. They keep their size at
/// every zoom, so that a mechanism can be read and grabbed.
const LINK_WIDTH: Pixels = px(14.);
const OUTLINE: Pixels = px(2.);
const JOINT_RADIUS: Pixels = px(5.);
const GROUND_SIZE: f32 = 12.;
const HATCHES: i32 = 4;
const SLIDER_SIZE: Pixels = px(22.);
const MOTOR_RADIUS: f32 = 15.;
const SPRING_WIDTH: f32 = 7.;
const SPRING_TURNS: usize = 8;
const ARC_PIECES: usize = 24;
const ANGLE_RADIUS: f32 = 26.;
const LIMITS_RADIUS: f32 = 36.;
/// How far a text is from the line or the arc that it belongs to.
const LABEL_DISTANCE: f32 = 18.;
/// Links that are shorter on the canvas have no room for texts.
const SHORTEST_LABELED: f32 = 36.;
/// Every fifth line of the grid is stronger.
const STRONG_LINE: i64 = 5;

#[derive(Debug, Deserialize)]
pub struct Frame {
    pub revision: u64,
    pub is_running: bool,
    pub is_at_start: bool,
    pub time: SharedString,
    pub speed: f32,
    pub has_gravity: bool,
    /// Why the mechanism does not move as it should.
    pub stopped: Option<SharedString>,
    pub advice: Option<SharedString>,
    /// The motor that needs more torque than it has.
    pub overload: Option<SharedString>,
    pub tool: Option<SharedString>,
    pub joints: Vec<Joint>,
    pub links: Vec<Link>,
    pub springs: Vec<Spring>,
    /// The edges of gears, cams, and rollers.
    #[serde(default)]
    pub wheels: Vec<Wheel>,
    /// Where the joints go whose paths are drawn.
    pub paths: Vec<Vec<[f32; 2]>>,
    /// The link, the spring, or the gears that are drawn at the moment.
    pub drawn: Option<[[f32; 2]; 2]>,
    pub hovered: Option<u32>,
    pub selected: Vec<u32>,
    pub part: Option<SelectedPart>,
    pub scopes: Vec<Scope>,
    pub sliders: Vec<ValueSlider>,
}

/// Positions are in millimetres, with y up.
#[derive(Debug, Deserialize)]
pub struct Joint {
    pub id: u32,
    pub at: [f32; 2],
    /// The angle of the line on which it slides, in degrees.
    pub slides: Option<f32>,
    pub is_fixed: bool,
    /// Whether the motor at the joint turns counterclockwise.
    pub motor: Option<bool>,
    pub limits: Option<Limits>,
}

/// The angles that a joint is allowed to have, in degrees.
#[derive(Clone, Copy, Debug, Deserialize)]
pub struct Limits {
    /// The direction from which they count.
    pub start: f32,
    pub lowest: f32,
    pub highest: f32,
    pub angle: f32,
}

#[derive(Debug, Deserialize)]
pub struct Link {
    pub id: u32,
    /// The places of its joints in the list of joints.
    pub joints: Vec<usize>,
    pub lengths: Vec<Length>,
}

/// The distance between two joints of a link.
#[derive(Debug, Deserialize)]
pub struct Length {
    pub joints: [usize; 2],
    pub text: SharedString,
    /// The row of the value that changes it.
    pub row: usize,
}

/// A length with its place on the canvas.
pub struct LengthLabel {
    pub link: u32,
    pub row: usize,
    pub text: SharedString,
    pub at: Point<Pixels>,
}

/// An angle at a joint, in degrees and counterclockwise.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Angle {
    pub at: [f32; 2],
    start: f32,
    sweep: f32,
    /// Whether it starts at a level line instead of a link.
    is_from_level: bool,
}

#[derive(Debug, Deserialize)]
pub struct Spring {
    pub id: u32,
    pub joints: Vec<usize>,
}

#[derive(Debug, Deserialize)]
pub struct Wheel {
    pub id: u32,
    /// The place of the link that it turns with.
    pub link: Option<usize>,
    pub outline: Vec<[f32; 2]>,
    /// Whether the material is inside of the edge.
    pub is_solid: bool,
}

impl Wheel {
    fn width(&self) -> f32 {
        let across = self.outline.iter().map(|at| at[0]);
        across.clone().fold(f32::MIN, f32::max) - across.fold(f32::MAX, f32::min)
    }
}

#[derive(Debug, Deserialize)]
pub struct SelectedPart {
    #[serde(flatten)]
    pub part: Part,
    /// What a plot can show of it.
    pub quantities: Vec<Quantity>,
    /// How it moves between its limits, if it is a motor that has them.
    pub motion: Option<ShownMotion>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Quantity {
    pub id: SharedString,
    pub name: SharedString,
}

impl LiveFrame for Frame {
    fn revision(&self) -> u64 {
        self.revision
    }

    fn is_running(&self) -> bool {
        self.is_running
    }

    fn part(&self) -> Option<&Part> {
        self.part.as_ref().map(|selected| &selected.part)
    }

    fn scopes(&self) -> &[Scope] {
        &self.scopes
    }

    fn sliders(&self) -> &[ValueSlider] {
        &self.sliders
    }
}

/// Turns y over: it grows up in a mechanism, and down on a canvas.
pub fn flipped([x, y]: [f32; 2]) -> [f32; 2] {
    // A plain minus would turn 0 into -0, which a person would see.
    [x, 0. - y]
}

/// Where a position is on the canvas, from its upper left corner.
fn place(at: [f32; 2], viewport: Viewport, canvas: Size<Pixels>) -> Point<Pixels> {
    let [x, y] = flipped(at);
    let [left, top] = viewport.origin(canvas);
    let scale = viewport.scale();
    point(px((x - left) * scale), px((y - top) * scale))
}

/// The place for a text next to the middle of a line, on the side that looks
/// away from `inside`. Without one it is above the line, or right of it.
fn beside([from, to]: [Point<Pixels>; 2], inside: Option<Point<Pixels>>) -> Option<Point<Pixels>> {
    let along = to - from;
    let length = along.magnitude() as f32;
    if length < SHORTEST_LABELED {
        return None;
    }
    let middle = from + along * 0.5;
    let across = point(-along.y / length, along.x / length);
    let is_outward = match inside {
        Some(inside) => {
            let offset = middle - inside;
            (across.x * offset.x.as_f32() + across.y * offset.y.as_f32()).as_f32() > 0.
        }
        None if across.y.abs() < px(0.1) => across.x > px(0.),
        None => across.y < px(0.),
    };
    let side = if is_outward { 1. } else { -1. };
    Some(middle + across * (side * LABEL_DISTANCE))
}

impl Angle {
    pub fn text(&self) -> SharedString {
        let text = format!("{:.1}", self.sweep);
        format!("{}°", text.strip_suffix(".0").unwrap_or(&text)).into()
    }

    pub fn label_at(&self, viewport: Viewport, canvas: Size<Pixels>) -> Point<Pixels> {
        let (sine, cosine) = (self.start + self.sweep / 2.).to_radians().sin_cos();
        let distance = ANGLE_RADIUS + LABEL_DISTANCE;
        moved(
            place(self.at, viewport, canvas),
            [cosine * distance, -sine * distance],
        )
    }
}

impl Frame {
    pub fn length_labels(&self, viewport: Viewport, canvas: Size<Pixels>) -> Vec<LengthLabel> {
        let mut labels = Vec::new();
        for link in &self.links {
            let joints = link.joints.iter();
            let corners: Vec<_> = joints
                .filter_map(|joint| self.joints.get(*joint))
                .map(|joint| place(joint.at, viewport, canvas))
                .collect();
            let inside = (corners.len() > 2).then(|| {
                let sum = corners.iter().fold(Point::default(), |sum, at| sum + *at);
                sum / corners.len() as f32
            });
            for length in &link.lengths {
                let [Some(from), Some(to)] = length.joints.map(|joint| self.joints.get(joint))
                else {
                    continue;
                };
                let ends = [from, to].map(|joint| place(joint.at, viewport, canvas));
                if let Some(at) = beside(ends, inside) {
                    labels.push(LengthLabel {
                        link: link.id,
                        row: length.row,
                        text: length.text.clone(),
                        at,
                    });
                }
            }
        }
        labels
    }

    pub fn place_of(
        &self,
        joint: usize,
        viewport: Viewport,
        canvas: Size<Pixels>,
    ) -> Option<Point<Pixels>> {
        Some(place(self.joints.get(joint)?.at, viewport, canvas))
    }

    /// The length of what is being drawn, with its place on the canvas.
    pub fn drawn_label(
        &self,
        viewport: Viewport,
        canvas: Size<Pixels>,
    ) -> Option<(SharedString, Point<Pixels>)> {
        let [from, to] = self.drawn?;
        let length = (to[0] - from[0]).hypot(to[1] - from[1]);
        let ends = [from, to].map(|at| place(at, viewport, canvas));
        let at = beside(ends, None).unwrap_or(moved(ends[0], [0., -LABEL_DISTANCE]));
        Some((format!("{} mm", (length * 10.).round() / 10.).into(), at))
    }

    /// The angles between the links at each joint. At a joint that is fixed to
    /// the ground, each link has its angle from a level line.
    pub fn angles(&self, scale: f32) -> Vec<Angle> {
        let mut angles = Vec::new();
        for (index, joint) in self.joints.iter().enumerate() {
            let links = self
                .links
                .iter()
                .filter(|link| link.joints.contains(&index));
            // The directions in which each link leaves the joint.
            let directions = links.map(|link| {
                let others = link.joints.iter().filter(|other| **other != index);
                others
                    .filter_map(|other| {
                        let to = self.joints.get(*other)?.at;
                        let [x, y] = [to[0] - joint.at[0], to[1] - joint.at[1]];
                        let has_room = x.hypot(y) * scale >= SHORTEST_LABELED;
                        has_room.then(|| y.atan2(x).to_degrees())
                    })
                    .collect::<Vec<_>>()
            });
            let directions: Vec<_> = directions.filter(|link| !link.is_empty()).collect();
            // An angle with limits is measured as they are.
            let limited = joint.limits.filter(|_| !directions.is_empty());
            angles.extend(limited.map(|limits| Angle {
                at: joint.at,
                start: limits.start,
                sweep: limits.angle,
                is_from_level: joint.is_fixed,
            }));
            if joint.is_fixed {
                let is_shown = |direction: f32| {
                    limited.is_some_and(|limits| {
                        let apart = (direction - limits.angle).rem_euclid(360.);
                        apart.min(360. - apart) < 0.1
                    })
                };
                let links = directions.iter().filter(|link| !is_shown(link[0]));
                angles.extend(links.map(|link| Angle {
                    at: joint.at,
                    start: 0.,
                    sweep: link[0].rem_euclid(360.),
                    is_from_level: true,
                }));
                continue;
            }
            // The limits are for the first two links.
            for pair in directions.windows(2).skip(usize::from(limited.is_some())) {
                let between = pair[0].iter().flat_map(|one| {
                    pair[1].iter().map(move |other| {
                        let sweep = (other - one).rem_euclid(360.);
                        if sweep <= 180. {
                            (*one, sweep)
                        } else {
                            (*other, 360. - sweep)
                        }
                    })
                });
                let smallest = between.min_by(|one, other| one.1.total_cmp(&other.1));
                angles.extend(smallest.map(|(start, sweep)| Angle {
                    at: joint.at,
                    start,
                    sweep,
                    is_from_level: false,
                }));
            }
        }
        angles
    }

    /// The part of the canvas that the mechanism needs, also while it moves.
    pub fn extent(&self) -> Option<Extent> {
        let joints = self.joints.iter().map(|joint| joint.at);
        let wheels = self.wheels.iter().flat_map(|wheel| wheel.outline.iter());
        let points = joints
            .chain(self.paths.iter().flatten().copied())
            .chain(wheels.copied());
        let extent = Extent::of(points.map(flipped));
        extent.min[0].is_finite().then_some(extent)
    }

    pub fn paint(
        &self,
        bounds: Bounds<Pixels>,
        viewport: Viewport,
        shows_angles: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let colors = cx.theme().colors();
        let painter = Painter {
            bounds,
            viewport,
            background: colors.editor_background,
            text: colors.text,
            muted: colors.text_muted,
            accent: colors.text_accent,
            grid: colors.border_variant,
        };
        let link_colors = cx.theme().accents().clone();
        painter.grid(window);
        for (index, path) in self.paths.iter().enumerate() {
            let color = link_colors.color_for_index(index as u32);
            painter.line(
                path.iter().map(|at| painter.on_canvas(*at)),
                px(1.5),
                color,
                window,
            );
        }
        for joint in &self.joints {
            if let Some(angle) = joint.slides {
                painter.guide(joint.at, angle, window);
            }
            if joint.is_fixed {
                painter.ground(joint.at, window);
            }
            let is_selected = self.selected.contains(&joint.id);
            if let Some(limits) = joint.limits.filter(|_| shows_angles || is_selected) {
                painter.limits(joint.at, limits, window);
            }
        }
        // Small wheels stay visible in front of large ones on the same shaft.
        let mut wheels: Vec<_> = self.wheels.iter().collect();
        wheels.sort_by(|one, other| other.width().total_cmp(&one.width()));
        for wheel in wheels {
            let color = wheel.link.map_or(painter.muted, |link| {
                link_colors.color_for_index(link as u32)
            });
            painter.wheel(wheel, color, self.outline(wheel.id, &painter), window);
        }
        for (index, link) in self.links.iter().enumerate() {
            let corners: Vec<_> = self.places(&link.joints, &painter).collect();
            let color = link_colors.color_for_index(index as u32);
            painter.link(&corners, color, self.outline(link.id, &painter), window);
        }
        for spring in &self.springs {
            if let [from, to] = self.places(&spring.joints, &painter).collect::<Vec<_>>()[..] {
                let color = self.outline(spring.id, &painter).unwrap_or(painter.text);
                painter.spring(from, to, color, window);
            }
        }
        if let Some(drawn) = self.drawn {
            let ends = drawn.map(|at| painter.on_canvas(at));
            painter.link(&ends, painter.accent, None, window);
        }
        if shows_angles {
            for angle in self.angles(viewport.scale()) {
                painter.angle(&angle, window);
            }
        }
        for joint in &self.joints {
            painter.joint(joint, self.outline(joint.id, &painter), window);
        }
    }

    fn places(&self, joints: &[usize], painter: &Painter) -> impl Iterator<Item = Point<Pixels>> {
        joints
            .iter()
            .filter_map(|index| self.joints.get(*index))
            .map(|joint| painter.on_canvas(joint.at))
    }

    /// The colour around an item that is selected or under the mouse.
    fn outline(&self, id: u32, painter: &Painter) -> Option<Hsla> {
        if self.selected.contains(&id) {
            Some(painter.accent)
        } else if self.hovered == Some(id) {
            Some(painter.muted)
        } else {
            None
        }
    }
}

struct Painter {
    bounds: Bounds<Pixels>,
    viewport: Viewport,
    background: Hsla,
    text: Hsla,
    muted: Hsla,
    accent: Hsla,
    grid: Hsla,
}

fn moved(from: Point<Pixels>, [x, y]: [f32; 2]) -> Point<Pixels> {
    from + point(px(x), px(y))
}

fn paint(path: PathBuilder, color: Hsla, window: &mut Window) {
    match path.build() {
        Ok(path) => window.paint_path(path, color),
        Err(error) => log::debug!("a part of the mechanism cannot be drawn: {error}"),
    }
}

/// The corners of the smallest shape without dents that holds all points.
fn hull(points: &[Point<Pixels>]) -> Vec<Point<Pixels>> {
    let mut sorted = points.to_vec();
    sorted.sort_by(|a, b| {
        let (a, b) = (a.map(|side| side.as_f32()), b.map(|side| side.as_f32()));
        a.x.total_cmp(&b.x).then(a.y.total_cmp(&b.y))
    });
    sorted.dedup();
    if sorted.len() < 3 {
        return sorted;
    }
    let half = |points: &mut dyn Iterator<Item = Point<Pixels>>| {
        let mut corners: Vec<Point<Pixels>> = Vec::new();
        for next in points {
            while let [.., before, last] = corners[..] {
                let (along, across) = (last - before, next - before);
                let turn =
                    along.x.as_f32() * across.y.as_f32() - along.y.as_f32() * across.x.as_f32();
                if turn > 0. {
                    break;
                }
                corners.pop();
            }
            corners.push(next);
        }
        corners.pop();
        corners
    };
    let mut corners = half(&mut sorted.iter().copied());
    corners.extend(half(&mut sorted.iter().rev().copied()));
    corners
}

impl Painter {
    fn on_canvas(&self, at: [f32; 2]) -> Point<Pixels> {
        self.bounds.origin + place(at, self.viewport, self.bounds.size)
    }

    /// The part of the turn that a joint is allowed to make.
    fn limits(&self, at: [f32; 2], limits: Limits, window: &mut Window) {
        let at = self.on_canvas(at);
        let span = limits.highest - limits.lowest;
        let mut corners = vec![at];
        corners.extend((0..=ARC_PIECES).map(|piece| {
            let share = piece as f32 / ARC_PIECES as f32;
            let degrees = limits.start + limits.lowest + span * share;
            let (sine, cosine) = degrees.to_radians().sin_cos();
            moved(at, [cosine * LIMITS_RADIUS, -sine * LIMITS_RADIUS])
        }));
        let mut allowed = PathBuilder::fill();
        allowed.add_polygon(&corners, true);
        paint(allowed, self.accent.opacity(0.15), window);
        for end in [corners.get(1), corners.last()].into_iter().flatten() {
            self.line([at, *end], px(1.5), self.accent, window);
        }
    }

    fn angle(&self, angle: &Angle, window: &mut Window) {
        let at = self.on_canvas(angle.at);
        let toward = |degrees: f32, radius: f32| {
            let (sine, cosine) = degrees.to_radians().sin_cos();
            moved(at, [cosine * radius, -sine * radius])
        };
        let arc = (0..=ARC_PIECES).map(|piece| {
            let share = piece as f32 / ARC_PIECES as f32;
            toward(angle.start + angle.sweep * share, ANGLE_RADIUS)
        });
        self.line(arc, px(1.5), self.muted, window);
        if angle.is_from_level {
            let level = [at, toward(0., ANGLE_RADIUS + 8.)];
            self.line(level, px(1.), self.muted.opacity(0.7), window);
        }
    }

    fn grid(&self, window: &mut Window) {
        let step = grid_step(self.viewport.scale());
        let start = self.viewport.origin(self.bounds.size);
        let end = self
            .viewport
            .position_at(Point::from(self.bounds.size), self.bounds.size);
        for axis in 0..2 {
            let first = (start[axis] / step).ceil() as i64;
            let last = (end[axis] / step).floor() as i64;
            for line in first..=last {
                let offset = px((line as f32 * step - start[axis]) * self.viewport.scale());
                let bounds = if axis == 0 {
                    let corner = self.bounds.origin + point(offset, px(0.));
                    Bounds::new(corner, size(px(1.), self.bounds.size.height))
                } else {
                    let corner = self.bounds.origin + point(px(0.), offset);
                    Bounds::new(corner, size(self.bounds.size.width, px(1.)))
                };
                let strength = if line % STRONG_LINE == 0 { 0.6 } else { 0.25 };
                window.paint_quad(fill(bounds, self.grid.opacity(strength)));
            }
        }
    }

    fn stroke(&self, width: Pixels) -> PathBuilder {
        PathBuilder::default().with_style(PathStyle::Stroke(StrokeOptions {
            line_width: width.into(),
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..StrokeOptions::default()
        }))
    }

    fn line(
        &self,
        points: impl IntoIterator<Item = Point<Pixels>>,
        width: Pixels,
        color: Hsla,
        window: &mut Window,
    ) {
        let mut points = points.into_iter();
        let (Some(first), Some(second)) = (points.next(), points.next()) else {
            return;
        };
        let mut path = self.stroke(width);
        path.move_to(first);
        path.line_to(second);
        for next in points {
            path.line_to(next);
        }
        paint(path, color, window);
    }

    fn link(
        &self,
        joints: &[Point<Pixels>],
        color: Hsla,
        outline: Option<Hsla>,
        window: &mut Window,
    ) {
        let corners = hull(joints);
        // Opaque, because the body and its rounded edge overlap.
        let body = self.background.blend(color.opacity(0.55));
        for (width, color) in [
            (LINK_WIDTH + OUTLINE * 2., outline.unwrap_or(color)),
            (LINK_WIDTH, body),
        ] {
            match corners[..] {
                [] => {}
                [only] => self.disc(only, width / 2., color, window),
                [from, to] => self.line([from, to], width, color, window),
                [first, ..] => {
                    let mut inside = PathBuilder::fill();
                    inside.add_polygon(&corners, true);
                    paint(inside, color, window);
                    let around = corners.iter().copied().chain([first]);
                    self.line(around, width, color, window);
                }
            }
        }
    }

    fn wheel(&self, wheel: &Wheel, color: Hsla, outline: Option<Hsla>, window: &mut Window) {
        let edge: Vec<_> = wheel.outline.iter().map(|at| self.on_canvas(*at)).collect();
        if wheel.is_solid {
            let mut inside = PathBuilder::fill();
            inside.add_polygon(&edge, true);
            paint(inside, self.background.blend(color.opacity(0.25)), window);
        }
        let width = if outline.is_some() { OUTLINE } else { px(1.5) };
        let around = edge.iter().copied().chain(edge.first().copied());
        self.line(around, width, outline.unwrap_or(color), window);
    }

    fn disc(&self, at: Point<Pixels>, radius: Pixels, color: Hsla, window: &mut Window) {
        let bounds = Bounds::centered_at(at, size(radius * 2., radius * 2.));
        window.paint_quad(fill(bounds, color).corner_radii(radius));
    }

    fn joint(&self, joint: &Joint, outline: Option<Hsla>, window: &mut Window) {
        let at = self.on_canvas(joint.at);
        if let Some(is_counterclockwise) = joint.motor {
            self.motor(at, is_counterclockwise, window);
        }
        let ring = outline.unwrap_or(self.text);
        let width = if outline.is_some() {
            OUTLINE * 2.
        } else {
            OUTLINE
        };
        self.disc(at, JOINT_RADIUS + width, ring, window);
        self.disc(at, JOINT_RADIUS, self.background, window);
        if joint.is_fixed {
            self.disc(at, JOINT_RADIUS / 2., self.text, window);
        }
    }

    /// A stand with hatches below it, as in drawings of mechanisms.
    fn ground(&self, at: [f32; 2], window: &mut Window) {
        let at = self.on_canvas(at);
        let foot = GROUND_SIZE * 1.6;
        let corners = [
            at,
            moved(at, [-GROUND_SIZE, foot]),
            moved(at, [GROUND_SIZE, foot]),
        ];
        let mut stand = PathBuilder::fill();
        stand.add_polygon(&corners, true);
        paint(
            stand,
            self.background.blend(self.muted.opacity(0.35)),
            window,
        );
        let [_, left, right] = corners;
        self.line([left, at, right], px(1.5), self.muted, window);
        let half = GROUND_SIZE * 1.5;
        let base = [moved(at, [-half, foot]), moved(at, [half, foot])];
        self.line(base, px(1.5), self.muted, window);
        for hatch in 0..=HATCHES {
            let x = half * (2. * hatch as f32 / HATCHES as f32 - 1.);
            let ends = [moved(at, [x, foot]), moved(at, [x - 5., foot + 6.])];
            self.line(ends, px(1.), self.muted, window);
        }
    }

    /// The line on which a joint slides, with a block on it.
    fn guide(&self, at: [f32; 2], angle: f32, window: &mut Window) {
        let at = self.on_canvas(at);
        let (sine, cosine) = angle.to_radians().sin_cos();
        let along = |distance: f32| moved(at, [cosine * distance, -sine * distance]);
        let length = self.bounds.size.width.as_f32() + self.bounds.size.height.as_f32();
        self.line(
            [along(-length), along(length)],
            px(1.),
            self.muted.opacity(0.7),
            window,
        );
        let half = SLIDER_SIZE.as_f32() / 2.;
        let block = [along(-half), along(half)];
        self.line(block, SLIDER_SIZE, self.muted, window);
        let inside = self.background.blend(self.muted.opacity(0.35));
        self.line(block, SLIDER_SIZE - OUTLINE, inside, window);
    }

    fn motor(&self, at: Point<Pixels>, is_counterclockwise: bool, window: &mut Window) {
        let turn = if is_counterclockwise { -1. } else { 1. };
        let on_ring = |angle: f32, radius: f32| {
            let (sine, cosine) = (turn * angle).to_radians().sin_cos();
            moved(at, [cosine * radius, sine * radius])
        };
        const END: f32 = 270.;
        let arc = (0..=ARC_PIECES)
            .map(|piece| on_ring(END * piece as f32 / ARC_PIECES as f32, MOTOR_RADIUS));
        self.line(arc, px(2.5), self.accent, window);
        let mut head = PathBuilder::fill();
        let tip = on_ring(END + 28., MOTOR_RADIUS);
        let corners = [
            tip,
            on_ring(END - 4., MOTOR_RADIUS - 5.),
            on_ring(END - 4., MOTOR_RADIUS + 5.),
        ];
        head.add_polygon(&corners, true);
        paint(head, self.accent, window);
    }

    fn spring(&self, from: Point<Pixels>, to: Point<Pixels>, color: Hsla, window: &mut Window) {
        let along = to - from;
        let length = along.magnitude() as f32;
        if length < 1. {
            return;
        }
        let across = point(-along.y / length, along.x / length);
        let steps = SPRING_TURNS * 2;
        let points = (0..=steps).map(|step| {
            let side = match step {
                _ if step <= 1 || step + 1 >= steps => 0.,
                _ if step % 2 == 0 => SPRING_WIDTH,
                _ => -SPRING_WIDTH,
            };
            from + along * (step as f32 / steps as f32) + across * side
        });
        self.line(points, px(2.), color, window);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(joints: &[([f32; 2], bool)], links: &[&[usize]]) -> Frame {
        let joints = joints.iter().enumerate();
        let joints: Vec<_> = joints
            .map(|(id, (at, is_fixed))| serde_json::json!({ "id": id, "at": at, "is_fixed": is_fixed }))
            .collect();
        let links = links.iter().enumerate();
        let links: Vec<_> = links
            .map(|(id, joints)| serde_json::json!({ "id": 100 + id, "joints": joints, "lengths": [] }))
            .collect();
        serde_json::from_value(serde_json::json!({
            "revision": 1, "is_running": false, "is_at_start": true, "time": "", "speed": 1.,
            "has_gravity": true, "joints": joints, "links": links, "springs": [], "paths": [],
            "selected": [], "scopes": [], "sliders": [],
        }))
        .unwrap()
    }

    #[test]
    fn test_angles_are_between_links_or_from_a_level_line() {
        let joints = [
            ([0., 0.], true),
            ([0., 50.], false),
            ([50., 50.], false),
            ([50., 100.], false),
        ];
        let texts = |frame: &Frame, scale: f32| -> Vec<_> {
            let angles = frame.angles(scale);
            angles
                .iter()
                .map(|angle| angle.text().to_string())
                .collect()
        };
        let chain = frame(&joints, &[&[0, 1], &[1, 2], &[2, 3]]);
        assert_eq!(texts(&chain, 1.), ["90°", "90°", "90°"]);
        assert_eq!(chain.angles(1.)[1].start, -90.);
        assert!(texts(&chain, 0.5).is_empty(), "there is no room");
        let mut limited = frame(&joints, &[&[0, 1], &[1, 2], &[2, 3]]);
        let limits = |angle: f32| Limits {
            start: 0.,
            lowest: -90.,
            highest: 100.,
            angle,
        };
        limited.joints[0].limits = Some(limits(90.));
        limited.joints[1].limits = Some(limits(-30.));
        assert_eq!(texts(&limited, 1.), ["90°", "-30°", "90°"]);
        let below = frame(&[([0., 0.], true), ([0., -50.], false)], &[&[0, 1]]);
        assert_eq!(texts(&below, 1.), ["270°"]);
    }

    #[test]
    fn test_a_length_is_outside_of_a_wide_link() {
        let at = |x: f32, y: f32| point(px(x), px(y));
        let level = [at(0., 0.), at(100., 0.)];
        assert_eq!(beside(level, None), Some(at(50., -LABEL_DISTANCE)));
        let below = Some(at(50., -30.));
        assert_eq!(beside(level, below), Some(at(50., LABEL_DISTANCE)));
        assert_eq!(beside([at(0., 0.), at(10., 0.)], None), None);
    }

    #[test]
    fn test_the_body_of_a_link_has_no_dents() {
        let at = |x: f32, y: f32| point(px(x), px(y));
        let corners = [at(0., 0.), at(4., 0.), at(4., 4.), at(0., 4.)];
        let mut points = corners.to_vec();
        points.extend([at(2., 1.), at(0., 0.), at(2., 0.)]);
        let hull = hull(&points);
        assert_eq!(hull.len(), 4);
        assert!(corners.iter().all(|corner| hull.contains(corner)));
        assert_eq!(super::hull(&[at(1., 1.), at(1., 1.)]).len(), 1);
    }
}
