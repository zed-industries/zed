//! What the simulator shows at one moment, and how it is painted.

use engineering_workbench::{Extent, LiveFrame, Part, Scope, ValueSlider, Viewport, grid_step};
use gpui::{
    App, Bounds, Hsla, LineCap, LineJoin, PathBuilder, PathStyle, Pixels, Point, SharedString,
    StrokeOptions, Window, fill, point, px, size,
};
use serde::Deserialize;
use ui::ActiveTheme as _;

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
    pub tool: Option<SharedString>,
    pub joints: Vec<Joint>,
    pub links: Vec<Link>,
    pub springs: Vec<Spring>,
    /// Where the joints go whose paths are drawn.
    pub paths: Vec<Vec<[f32; 2]>>,
    /// The link or the spring that is drawn at the moment.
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
}

#[derive(Debug, Deserialize)]
pub struct Link {
    pub id: u32,
    /// The places of its joints in the list of joints.
    pub joints: Vec<usize>,
}

#[derive(Debug, Deserialize)]
pub struct Spring {
    pub id: u32,
    pub joints: Vec<usize>,
}

#[derive(Debug, Deserialize)]
pub struct SelectedPart {
    #[serde(flatten)]
    pub part: Part,
    /// What a plot can show of it.
    pub quantities: Vec<Quantity>,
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

impl Frame {
    /// The part of the canvas that the mechanism needs, also while it moves.
    pub fn extent(&self) -> Option<Extent> {
        let joints = self.joints.iter().map(|joint| joint.at);
        let points = joints.chain(self.paths.iter().flatten().copied());
        let extent = Extent::of(points.map(flipped));
        extent.min[0].is_finite().then_some(extent)
    }

    pub fn paint(
        &self,
        bounds: Bounds<Pixels>,
        viewport: Viewport,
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
        let [x, y] = flipped(at);
        let [left, top] = self.viewport.origin(self.bounds.size);
        let scale = self.viewport.scale();
        moved(self.bounds.origin, [(x - left) * scale, (y - top) * scale])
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
