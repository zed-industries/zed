//! The tools that draw in a sketch with clicks. They only collect the points
//! and show what is coming; the engine makes the curves.

use std::f64::consts::TAU;

use serde_json::{Map, Value, json};

use crate::layout::{Kind, Operation};

const CURVE_STEPS: usize = 64;
const FIRST_SIDES: u32 = 6;
const MOST_SIDES: u32 = 64;

pub type Position = [f64; 2];

/// What the points become, to show it while a person draws.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Shape {
    Line,
    Rectangle,
    CenterRectangle,
    TiltedRectangle,
    Circle,
    CircleAcross,
    CircleThrough,
    ArcThrough,
    ArcAround,
    Polygon,
    Slot,
    Ellipse,
    Spline,
}

/// What a click gives to the command.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    Point(&'static str),
    /// A list with at least two points and at most as many as given here.
    Points(&'static str, usize),
    /// How far the click is from the first point.
    Distance(&'static str),
    /// Twice how far the click is from the line through the first two points.
    Across(&'static str),
    /// The distance and the direction, in degrees, from the first point.
    Vertex(&'static str, &'static str),
}

/// A drawing tool in use.
#[derive(Clone, Debug)]
pub struct Drawing {
    pub operation: &'static Operation,
    shape: Shape,
    steps: &'static [Step],
    points: Vec<Position>,
    /// Where the lines that hang together began.
    chain_start: Option<Position>,
    pub pointer: Option<Position>,
    pub sides: u32,
}

/// A length as the engine should store it, without digits that nobody chose.
pub fn rounded(length: f64) -> f64 {
    (length * 10_000.).round() / 10_000.
}

fn minus(one: Position, other: Position) -> Position {
    [one[0] - other[0], one[1] - other[1]]
}

pub fn distance(one: Position, other: Position) -> f64 {
    let [x, y] = minus(one, other);
    x.hypot(y)
}

fn direction(from: Position, to: Position) -> f64 {
    let [x, y] = minus(to, from);
    y.atan2(x)
}

/// How far a point is from the line through two others.
fn distance_to_line(point: Position, [start, end]: [Position; 2]) -> f64 {
    let (along, to) = (minus(end, start), minus(point, start));
    let length = along[0].hypot(along[1]).max(f64::MIN_POSITIVE);
    (along[0] * to[1] - along[1] * to[0]).abs() / length
}

impl Drawing {
    pub fn new(operation: &'static Operation) -> Option<Self> {
        let Kind::Draw(shape, steps) = operation.kind else {
            return None;
        };
        Some(Self {
            operation,
            shape,
            steps,
            points: Vec::new(),
            chain_start: None,
            pointer: None,
            sides: FIRST_SIDES,
        })
    }

    pub fn has_sides(&self) -> bool {
        self.shape == Shape::Polygon
    }

    pub fn change_sides(&mut self, by: i32) {
        self.sides = self.sides.saturating_add_signed(by).clamp(3, MOST_SIDES);
    }

    pub fn has_points(&self) -> bool {
        !self.points.is_empty()
    }

    pub fn last_point(&self) -> Option<Position> {
        self.points.last().copied()
    }

    /// Whether a person says when the shape is complete.
    pub fn is_open_ended(&self) -> bool {
        self.wanted().is_none()
    }

    fn wanted(&self) -> Option<usize> {
        self.steps.iter().try_fold(0, |wanted, step| match step {
            Step::Points(_, usize::MAX) => None,
            Step::Points(_, most) => Some(wanted + most),
            _ => Some(wanted + 1),
        })
    }

    pub fn clear(&mut self) {
        self.points.clear();
        self.chain_start = None;
    }

    /// Takes a click. Returns the parameters of the command when it was the
    /// last one that the shape needs.
    pub fn add(&mut self, point: Position) -> Option<Value> {
        let is_flat = |other: Position| point[0] == other[0] || point[1] == other[1];
        let is_useless = match self.shape {
            Shape::Rectangle | Shape::CenterRectangle => self.last_point().is_some_and(is_flat),
            _ => self.points.contains(&point),
        };
        if is_useless {
            return None;
        }
        self.points.push(point);
        (Some(self.points.len()) == self.wanted()).then(|| self.take())
    }

    /// Ends a shape with any number of points.
    pub fn finish(&mut self) -> Option<Value> {
        (self.is_open_ended() && self.points.len() > 1).then(|| self.take())
    }

    fn take(&mut self) -> Value {
        let parameters = self.parameters();
        let points = std::mem::take(&mut self.points);
        // The next line starts where this one ends, until the outline closes.
        if self.operation.command == "sketch.line"
            && let [start, end] = points[..]
        {
            let chain_start = *self.chain_start.get_or_insert(start);
            if chain_start == end {
                self.chain_start = None;
            } else {
                self.points.push(end);
            }
        }
        parameters
    }

    fn parameters(&self) -> Value {
        let mut parameters = Map::new();
        let mut points = self.points.iter().copied();
        let first = self.points.first().copied().unwrap_or_default();
        let second = self.points.get(1).copied().unwrap_or_default();
        for step in self.steps {
            if let Step::Points(name, _) = step {
                parameters.insert((*name).into(), json!(points.by_ref().collect::<Vec<_>>()));
                continue;
            }
            let Some(point) = points.next() else {
                break;
            };
            match step {
                Step::Point(name) => {
                    parameters.insert((*name).into(), json!(point));
                }
                Step::Distance(name) => {
                    parameters.insert((*name).into(), json!(rounded(distance(first, point))));
                }
                Step::Across(name) => {
                    let width = 2. * distance_to_line(point, [first, second]);
                    parameters.insert((*name).into(), json!(rounded(width)));
                }
                Step::Vertex(radius, angle) => {
                    parameters.insert((*radius).into(), json!(rounded(distance(first, point))));
                    let turn = direction(first, point).to_degrees();
                    parameters.insert((*angle).into(), json!(rounded(turn)));
                }
                Step::Points(..) => {}
            }
        }
        if self.has_sides() {
            parameters.insert("sides".into(), json!(self.sides));
        }
        Value::Object(parameters)
    }

    /// The shape as it would be with a last click at the pointer.
    pub fn outline(&self) -> Vec<Position> {
        let mut points = self.points.clone();
        if let Some(pointer) = self.pointer
            && !points.is_empty()
            && !points.contains(&pointer)
        {
            points.push(pointer);
        }
        outline(self.shape, &points, self.sides)
    }

    /// The size of what is being drawn, next to the pointer.
    pub fn size(&self) -> Option<String> {
        let (first, last) = (*self.points.first()?, self.pointer?);
        let previous = self.last_point()?;
        let [width, height] = minus(last, first).map(|side| rounded(side.abs()));
        Some(match self.shape {
            Shape::Rectangle => format!("{width} × {height} mm"),
            Shape::CenterRectangle => {
                format!("{} × {} mm", rounded(2. * width), rounded(2. * height))
            }
            Shape::Circle | Shape::CircleAcross if self.points.len() == 1 => {
                let across = distance(first, last);
                let is_radius = self.shape == Shape::Circle;
                let diameter = if is_radius { 2. * across } else { across };
                format!("Ø {} mm", shown(diameter))
            }
            Shape::Slot if self.points.len() == 2 => {
                let width = 2. * distance_to_line(last, [first, previous]);
                format!("{} mm wide", shown(width))
            }
            _ => format!("{} mm", shown(distance(previous, last))),
        })
    }
}

fn shown(length: f64) -> f64 {
    (length * 100.).round() / 100.
}

fn outline(shape: Shape, points: &[Position], sides: u32) -> Vec<Position> {
    match (shape, points) {
        (_, []) => Vec::new(),
        (Shape::Line, _) => points.to_vec(),
        (Shape::Rectangle, [[left, bottom], [right, top], ..]) => closed(vec![
            [*left, *bottom],
            [*right, *bottom],
            [*right, *top],
            [*left, *top],
        ]),
        (Shape::CenterRectangle, [center, corner, ..]) => {
            let [width, height] = minus(*corner, *center);
            let other = [center[0] - width, center[1] - height];
            outline(Shape::Rectangle, &[other, *corner], sides)
        }
        (Shape::TiltedRectangle, [start, end, side, ..]) => {
            // The third point only says how far the opposite side is away.
            let along = minus(*end, *start);
            let square = [-along[1], along[0]];
            let to = minus(*side, *start);
            let share = (to[0] * square[0] + to[1] * square[1])
                / (square[0].powi(2) + square[1].powi(2)).max(f64::MIN_POSITIVE);
            let across = square.map(|side| side * share);
            let moved = |point: &Position| [point[0] + across[0], point[1] + across[1]];
            closed(vec![*start, *end, moved(end), moved(start)])
        }
        (Shape::Circle, [center, point, ..]) => arc(*center, distance(*center, *point), 0., TAU),
        (Shape::CircleAcross, [one, other, ..]) => {
            let center = [(one[0] + other[0]) / 2., (one[1] + other[1]) / 2.];
            arc(center, distance(center, *one), 0., TAU)
        }
        (Shape::CircleThrough, [one, two, three, ..]) => match circle_through([*one, *two, *three])
        {
            Some(center) => arc(center, distance(center, *one), 0., TAU),
            None => points.to_vec(),
        },
        (Shape::ArcThrough, [start, end, through, ..]) => {
            let Some(center) = circle_through([*start, *end, *through]) else {
                return vec![*start, *end];
            };
            let from = direction(center, *start);
            let to = |point: &Position| (direction(center, *point) - from).rem_euclid(TAU);
            let sweep = to(end);
            let sweep = if to(through) < sweep {
                sweep
            } else {
                sweep - TAU
            };
            arc(center, distance(center, *start), from, sweep)
        }
        (Shape::ArcAround, [center, start, end, ..]) => {
            let from = direction(*center, *start);
            let sweep = (direction(*center, *end) - from).rem_euclid(TAU);
            arc(*center, distance(*center, *start), from, sweep)
        }
        (Shape::Polygon, [center, corner, ..]) => {
            let (radius, first) = (distance(*center, *corner), direction(*center, *corner));
            (0..=sides)
                .map(|side| {
                    let angle = first + TAU * f64::from(side) / f64::from(sides.max(1));
                    on_circle(*center, radius, angle)
                })
                .collect()
        }
        (Shape::Slot, [start, end, side, ..]) => {
            let radius = distance_to_line(*side, [*start, *end]);
            let along = direction(*start, *end);
            let quarter = TAU / 4.;
            let mut outline = arc(*end, radius, along - quarter, TAU / 2.);
            outline.extend(arc(*start, radius, along + quarter, TAU / 2.));
            closed(outline)
        }
        (Shape::Ellipse, [center, major, side, ..]) => {
            ellipse(*center, *major, distance(*center, *side))
        }
        (Shape::Spline, _) => fitted_spline(points),
        _ => points.to_vec(),
    }
}

fn closed(mut points: Vec<Position>) -> Vec<Position> {
    points.extend(points.first().copied());
    points
}

fn on_circle(center: Position, radius: f64, angle: f64) -> Position {
    [
        center[0] + radius * angle.cos(),
        center[1] + radius * angle.sin(),
    ]
}

pub fn arc(center: Position, radius: f64, start: f64, sweep: f64) -> Vec<Position> {
    (0..=CURVE_STEPS)
        .map(|step| {
            let share = step as f64 / CURVE_STEPS as f64;
            on_circle(center, radius, start + sweep * share)
        })
        .collect()
}

/// An arc that runs counterclockwise from one point to another.
pub fn arc_between(center: Position, radius: f64, ends: [Position; 2]) -> Vec<Position> {
    let [start, end] = ends.map(|end| direction(center, end));
    arc(center, radius, start, (end - start).rem_euclid(TAU))
}

pub fn ellipse(center: Position, major: Position, minor_radius: f64) -> Vec<Position> {
    let along = minus(major, center);
    let length = along[0].hypot(along[1]).max(f64::MIN_POSITIVE);
    let across = [-along[1] / length, along[0] / length];
    arc([0.; 2], 1., 0., TAU)
        .into_iter()
        .map(|[x, y]| {
            std::array::from_fn(|axis| {
                center[axis] + along[axis] * x + across[axis] * minor_radius * y
            })
        })
        .collect()
}

/// The middle of the circle through three points that are not on one line.
fn circle_through([one, two, three]: [Position; 3]) -> Option<Position> {
    let ([x1, y1], [x2, y2]) = (minus(two, one), minus(three, one));
    let twice_area = 2. * (x1 * y2 - y1 * x2);
    if twice_area.abs() < 1e-9 {
        return None;
    }
    let (first, second) = (x1 * x1 + y1 * y1, x2 * x2 + y2 * y2);
    Some([
        one[0] + (y2 * first - y1 * second) / twice_area,
        one[1] + (x1 * second - x2 * first) / twice_area,
    ])
}

/// The smooth curve through points that bends as little as possible.
pub fn fitted_spline(points: &[Position]) -> Vec<Position> {
    if points.len() < 3 {
        return points.to_vec();
    }
    let lengths: Vec<f64> = points
        .windows(2)
        .map(|ends| distance(ends[0], ends[1]).max(1e-9))
        .collect();
    let bends: [Vec<f64>; 2] = std::array::from_fn(|axis| {
        let slope = |index: usize| (points[index + 1][axis] - points[index][axis]) / lengths[index];
        let last = points.len() - 1;
        let (mut shares, mut bends) = (vec![0.; points.len()], vec![0.; points.len()]);
        for index in 1..last {
            let (before, after) = (lengths[index - 1], lengths[index]);
            let pivot = 2. * (before + after) - before * shares[index - 1];
            shares[index] = after / pivot;
            bends[index] =
                (6. * (slope(index) - slope(index - 1)) - before * bends[index - 1]) / pivot;
        }
        for index in (1..last).rev() {
            bends[index] -= shares[index] * bends[index + 1];
        }
        bends
    });
    let mut curve = Vec::new();
    for (index, length) in lengths.iter().enumerate() {
        for step in 0..=CURVE_STEPS / 4 {
            let to = step as f64 / (CURVE_STEPS / 4) as f64;
            let from = 1. - to;
            curve.push(std::array::from_fn(|axis| {
                let bend = &bends[axis];
                from * points[index][axis]
                    + to * points[index + 1][axis]
                    + length * length / 6.
                        * ((from.powi(3) - from) * bend[index]
                            + (to.powi(3) - to) * bend[index + 1])
            }));
        }
    }
    curve
}

/// The curve that control points pull, which starts and ends at the outer ones.
pub fn control_spline(points: &[Position], degree: usize) -> Vec<Position> {
    let degree = degree.min(points.len().saturating_sub(1));
    if degree == 0 {
        return points.to_vec();
    }
    let spans = points.len() - degree;
    let knot = |index: usize| index.saturating_sub(degree).min(spans) as f64;
    let steps = CURVE_STEPS.max(spans * 16);
    (0..=steps)
        .map(|step| {
            let at = spans as f64 * step as f64 / steps as f64;
            let span = (at as usize).min(spans - 1) + degree;
            let mut pulled: Vec<Position> = points[span - degree..=span].to_vec();
            for level in 1..=degree {
                for index in (level..=degree).rev() {
                    let first = knot(span - degree + index);
                    let last = knot(span + 1 + index - level);
                    let share = (at - first) / (last - first).max(f64::MIN_POSITIVE);
                    pulled[index] = std::array::from_fn(|axis| {
                        pulled[index - 1][axis] * (1. - share) + pulled[index][axis] * share
                    });
                }
            }
            pulled[degree]
        })
        .collect()
}

pub fn conic([start, apex, end]: [Position; 3], fullness: f64) -> Vec<Position> {
    let weight = fullness / (1. - fullness).max(1e-6);
    (0..=CURVE_STEPS)
        .map(|step| {
            let to = step as f64 / CURVE_STEPS as f64;
            let from = 1. - to;
            let shares = [from * from, 2. * from * to * weight, to * to];
            let sum: f64 = shares.iter().sum();
            std::array::from_fn(|axis| {
                (shares[0] * start[axis] + shares[1] * apex[axis] + shares[2] * end[axis]) / sum
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::operation;

    fn tool(command: &str) -> Drawing {
        Drawing::new(operation(command).unwrap()).unwrap()
    }

    fn is_close(one: Position, other: Position) -> bool {
        distance(one, other) < 1e-6
    }

    #[test]
    fn test_clicks_become_parameters() {
        let mut slot = tool("sketch.slot.center_to_center");
        assert_eq!(slot.add([0., 0.]), None);
        assert_eq!(slot.add([0., 0.]), None, "the same point twice");
        assert_eq!(slot.add([20., 0.]), None);
        slot.pointer = Some([10., 3.]);
        assert_eq!(slot.size().unwrap(), "6 mm wide");
        let parameters = json!({ "p0": [0., 0.], "p1": [20., 0.], "width": 6. });
        assert_eq!(slot.add([10., 3.]), Some(parameters));
        assert!(!slot.has_points());

        let mut polygon = tool("sketch.polygon.inscribed");
        polygon.change_sides(-1);
        polygon.add([0., 0.]);
        let parameters = json!({ "center": [0., 0.], "radius": 5., "angle": 90., "sides": 5 });
        assert_eq!(polygon.add([0., 5.]), Some(parameters));

        let mut spline = tool("sketch.spline.fit_point");
        spline.add([0., 0.]);
        assert_eq!(spline.finish(), None);
        spline.add([5., 5.]);
        spline.add([10., 0.]);
        let parameters = json!({ "points": [[0., 0.], [5., 5.], [10., 0.]] });
        assert_eq!(spline.finish(), Some(parameters));
    }

    #[test]
    fn test_lines_hang_together_until_the_outline_closes() {
        let mut line = tool("sketch.line");
        line.add([0., 0.]);
        assert!(line.add([10., 0.]).is_some());
        assert!(line.add([10., 10.]).is_some());
        assert_eq!(line.last_point(), Some([10., 10.]));
        assert!(line.add([0., 0.]).is_some());
        assert!(!line.has_points());
    }

    #[test]
    fn test_curves_pass_where_they_should() {
        let arc = outline(Shape::ArcThrough, &[[10., 0.], [-10., 0.], [0., -10.]], 0);
        assert!(is_close(arc[0], [10., 0.]) && is_close(arc[CURVE_STEPS], [-10., 0.]));
        assert!(is_close(arc[CURVE_STEPS / 2], [0., -10.]));
        let points = [[0., 0.], [5., 8.], [12., 1.]];
        let spline = fitted_spline(&points);
        for point in points {
            assert!(spline.iter().any(|other| is_close(*other, point)));
        }
        let pulled = control_spline(&[[0., 0.], [0., 9.], [9., 9.], [9., 0.], [20., 0.]], 3);
        assert!(is_close(pulled[0], [0., 0.]));
        assert!(is_close(*pulled.last().unwrap(), [20., 0.]));
        let middle = conic([[0., 0.], [5., 10.], [10., 0.]], 0.5)[CURVE_STEPS / 2];
        assert!(is_close(middle, [5., 5.]));
    }
}
