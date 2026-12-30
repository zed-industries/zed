//! Exact places that a click is drawn to: corners, middles and centers, and
//! where the lines of a sketch meet.

use engineering_workbench::camera::{
    Plane, Ray, Segment, Vector, cross, dot, normalized, subtract,
};

use crate::{
    drawing::{Position, distance},
    part::{Part, Sketch, point_on},
};

/// How far, in millimetres, something can be from a plane and still lie on it.
const ON_PLANE: f32 = 1e-2;
/// The most that a round line turns from one of its straight pieces to the
/// next, as a cosine. The corners of a shape turn more.
const ROUND_TURN: f32 = 0.86;
const STRAIGHT_TURN: f32 = 0.999_99;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Snap {
    pub point: Vector,
    pub title: &'static str,
}

/// A line of a sketch or an edge of a face, in the plane that is looked at.
enum Path {
    Line([Position; 2]),
    Circle {
        center: Position,
        radius: f64,
        points: Vec<Position>,
    },
    Curve,
}

impl Path {
    fn new(points: Vec<Position>) -> Self {
        if let [start, end] = points.as_slice() {
            return Path::Line([*start, *end]);
        }
        match circle_through(&points) {
            Some((center, radius)) => Path::Circle {
                center,
                radius,
                points,
            },
            None => Path::Curve,
        }
    }

    /// Whether a point on the endless line or the full circle is on the part of
    /// it that is there.
    fn holds(&self, point: Position) -> bool {
        match self {
            Path::Line([start, end]) => distance_to_piece(point, [*start, *end]) < 1e-3,
            // The pieces of a circle pass a little inside of it.
            Path::Circle { radius, points, .. } => points
                .windows(2)
                .any(|piece| distance_to_piece(point, [piece[0], piece[1]]) < 1e-3 + radius * 0.02),
            Path::Curve => false,
        }
    }

    fn crossings(&self, other: &Path) -> Vec<Position> {
        let crossings = match (self, other) {
            (Path::Line(one), Path::Line(other)) => {
                line_crossing(*one, *other).into_iter().collect()
            }
            (Path::Line(line), Path::Circle { center, radius, .. })
            | (Path::Circle { center, radius, .. }, Path::Line(line)) => {
                circle_crossings(*line, *center, *radius)
            }
            (
                Path::Circle { center, radius, .. },
                Path::Circle {
                    center: other,
                    radius: other_radius,
                    ..
                },
            ) => {
                let apart = distance(*center, *other);
                if apart < 1e-6 {
                    return Vec::new();
                }
                // Both circles cross the line through the points where they meet.
                let along = (apart * apart + radius * radius - other_radius * other_radius)
                    / (2. * apart * apart);
                let towards = [other[0] - center[0], other[1] - center[1]];
                let middle = [
                    center[0] + towards[0] * along,
                    center[1] + towards[1] * along,
                ];
                let line = [middle, [middle[0] - towards[1], middle[1] + towards[0]]];
                circle_crossings(line, *center, *radius)
            }
            _ => Vec::new(),
        };
        let is_on_both = |point: &Position| self.holds(*point) && other.holds(*point);
        crossings.into_iter().filter(is_on_both).collect()
    }
}

fn distance_to_piece(point: Position, [start, end]: [Position; 2]) -> f64 {
    let along = [end[0] - start[0], end[1] - start[1]];
    let length = along[0] * along[0] + along[1] * along[1];
    let share = if length > 0. {
        let share = (point[0] - start[0]) * along[0] + (point[1] - start[1]) * along[1];
        (share / length).clamp(0., 1.)
    } else {
        0.
    };
    let nearest = [start[0] + along[0] * share, start[1] + along[1] * share];
    distance(point, nearest)
}

fn middle([start, end]: [Position; 2]) -> Position {
    [(start[0] + end[0]) / 2., (start[1] + end[1]) / 2.]
}

/// Where two endless lines cross, unless they are parallel.
fn line_crossing([start, end]: [Position; 2], [from, to]: [Position; 2]) -> Option<Position> {
    let one = [end[0] - start[0], end[1] - start[1]];
    let other = [to[0] - from[0], to[1] - from[1]];
    let slope = one[0] * other[1] - one[1] * other[0];
    if slope.abs() < 1e-9 * distance(start, end) * distance(from, to) {
        return None;
    }
    let offset = [from[0] - start[0], from[1] - start[1]];
    let share = (offset[0] * other[1] - offset[1] * other[0]) / slope;
    Some([start[0] + one[0] * share, start[1] + one[1] * share])
}

fn circle_crossings([start, end]: [Position; 2], center: Position, radius: f64) -> Vec<Position> {
    let length = distance(start, end);
    if length < 1e-9 {
        return Vec::new();
    }
    let along = [(end[0] - start[0]) / length, (end[1] - start[1]) / length];
    let offset = [center[0] - start[0], center[1] - start[1]];
    let nearest = offset[0] * along[0] + offset[1] * along[1];
    let aside = offset[0] * along[1] - offset[1] * along[0];
    let half = radius * radius - aside * aside;
    // A line that only touches the circle can miss it by a rounding error.
    if half < -1e-6 * radius * radius {
        return Vec::new();
    }
    let half = half.max(0.).sqrt();
    let at = |share: f64| [start[0] + along[0] * share, start[1] + along[1] * share];
    vec![at(nearest - half), at(nearest + half)]
}

fn circle_through(points: &[Position]) -> Option<(Position, f64)> {
    if points.len() < 4 {
        return None;
    }
    let [one, two, three] = [0, points.len() / 3, points.len() * 2 / 3].map(|index| points[index]);
    let upright = |[start, end]: [Position; 2]| {
        let middle = middle([start, end]);
        let across = [start[1] - end[1], end[0] - start[0]];
        [middle, [middle[0] + across[0], middle[1] + across[1]]]
    };
    let center = line_crossing(upright([one, two]), upright([two, three]))?;
    let radius = distance(center, one);
    let is_round = points
        .iter()
        .all(|point| (distance(*point, center) - radius).abs() < 1e-3 * radius.max(1.));
    is_round.then_some((center, radius))
}

/// Puts the straight pieces that the engine sends together again: a round edge
/// comes as many of them.
fn edges_of(pieces: &[Segment]) -> Vec<Vec<Vector>> {
    let mut edges: Vec<Vec<Vector>> = Vec::new();
    let length = |piece: &Segment| {
        let along = subtract(piece.end, piece.start);
        dot(along, along).sqrt()
    };
    let mut last: Option<&Segment> = None;
    for piece in pieces {
        let joined = last.filter(|last| {
            let gap = subtract(piece.start, last.end);
            let turn = dot(
                normalized(subtract(last.end, last.start)),
                normalized(subtract(piece.end, piece.start)),
            );
            let share = length(last) / length(piece).max(f32::EPSILON);
            let is_round = turn > ROUND_TURN && turn < STRAIGHT_TURN;
            dot(gap, gap) < ON_PLANE * ON_PLANE && is_round && (0.95..1.05).contains(&share)
        });
        match edges.last_mut().filter(|_| joined.is_some()) {
            Some(edge) => edge.push(piece.end),
            None => edges.push(vec![piece.start, piece.end]),
        }
        last = Some(piece);
    }
    edges
}

impl Part {
    /// The exact place on a flat face that is nearest to where it is seen.
    pub fn snap_on_face(&self, ray: Ray, reach: f32) -> Option<Snap> {
        let (index, seen) = self.face_at(ray)?;
        if !self.is_flat(index) {
            return None;
        }
        let plane = self.plane_of(index, seen)?;
        let edges = self.edges.get(self.faces.get(index)?.edges.clone())?;
        let middle = self.middle_of(index).map(|point| (point, "Middle of Face"));
        self.snap(plane, [0.; 2], reach, edges, middle)
    }

    /// The same in the open sketch, where the edges of the part count too.
    pub fn snap_in_sketch(&self, at: Position, reach: f32) -> Option<Snap> {
        let plane = self.active_sketch.as_ref()?.plane;
        self.snap(plane, at, reach, &self.edges, None)
    }

    fn snap(
        &self,
        plane: Plane,
        at: Position,
        reach: f32,
        edges: &[Segment],
        middle_of_face: Option<(Vector, &'static str)>,
    ) -> Option<Snap> {
        let normal = plane.normal();
        let is_on_plane =
            |point: Vector| dot(subtract(point, plane.origin), normal).abs() < ON_PLANE;
        let flat = |point: Vector| plane.position_of(point).map(f64::from);

        let edges: Vec<_> = edges
            .iter()
            .filter(|edge| is_on_plane(edge.start) && is_on_plane(edge.end))
            .copied()
            .collect();
        let mut places = Vec::new();
        for edge in edges_of(&edges) {
            match Path::new(edge.into_iter().map(flat).collect()) {
                Path::Line(line) => {
                    places.extend(line.map(|corner| (corner, "Corner")));
                    places.push((middle(line), "Midpoint"));
                }
                Path::Circle { center, .. } => places.push((center, "Center")),
                Path::Curve => {}
            }
        }

        let is_flush = |sketch: &&Sketch| {
            let turned = cross(sketch.plane.normal(), normal);
            is_on_plane(sketch.plane.origin) && dot(turned, turned) < 1e-8
        };
        let open = self.active_sketch.iter();
        let sketches: Vec<_> = open.chain(&self.sketches).filter(is_flush).collect();
        let mut paths = Vec::new();
        for sketch in &sketches {
            let known = |position: Position| flat(point_on(sketch.plane, position));
            let curves = sketch.curves.iter();
            paths.extend(
                curves.map(|curve| Path::new(curve.points.iter().copied().map(known).collect())),
            );
            places.extend(sketch.points.iter().map(|point| (known(point.at), "Point")));
        }
        for path in &paths {
            match path {
                Path::Line(line) => places.push((middle(*line), "Midpoint")),
                Path::Circle { center, .. } => places.push((*center, "Center")),
                Path::Curve => {}
            }
        }
        let reach = f64::from(reach);
        // Only lines that pass the pointer can cross next to it.
        let near: Vec<_> = paths
            .iter()
            .filter(|path| match path {
                Path::Line(line) => distance_to_piece(at, *line) <= reach,
                Path::Circle { center, radius, .. } => {
                    (distance(*center, at) - radius).abs() <= reach
                }
                Path::Curve => false,
            })
            .collect();
        for (index, path) in near.iter().enumerate() {
            for other in near.iter().skip(index + 1) {
                let crossings = path.crossings(other).into_iter();
                places.extend(crossings.map(|place| (place, "Intersection")));
            }
        }
        places.extend(middle_of_face.map(|(point, title)| (flat(point), title)));

        let (place, title, _) = places
            .into_iter()
            .map(|(place, title)| (place, title, distance(place, at)))
            .filter(|(_, _, away)| *away <= reach)
            .min_by(|(_, _, one), (_, _, other)| one.total_cmp(other))?;
        Some(Snap {
            point: point_on(plane, place),
            title,
        })
    }

    /// The middle of the area of a flat face.
    fn middle_of(&self, face: usize) -> Option<Vector> {
        let corners = self.indices.get(self.faces.get(face)?.indices.clone())?;
        let (mut middle, mut total) = ([0.; 3], 0.);
        for triangle in corners.as_chunks::<3>().0 {
            let corners = triangle.map(|corner| self.vertices.get(corner as usize));
            let [Some(one), Some(two), Some(three)] = corners else {
                continue;
            };
            let [one, two, three] = [one, two, three].map(|corner| corner.position);
            let across = cross(subtract(two, one), subtract(three, one));
            let area = dot(across, across).sqrt();
            total += area;
            for side in 0..3 {
                middle[side] += area * (one[side] + two[side] + three[side]) / 3.;
            }
        }
        (total > 0.).then(|| middle.map(|side| side / total))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn circle(center: Position, radius: f64) -> Path {
        let points = (0..=24).map(|step| {
            let (sine, cosine) = (f64::from(step) * std::f64::consts::TAU / 24.).sin_cos();
            [center[0] + radius * cosine, center[1] + radius * sine]
        });
        Path::new(points.collect())
    }

    fn assert_crossings(one: &Path, other: &Path, expected: &[Position]) {
        for (one, other) in [(one, other), (other, one)] {
            let mut found = one.crossings(other);
            found.sort_by(|one, other| one[1].total_cmp(&other[1]));
            assert_eq!(found.len(), expected.len(), "{found:?}");
            for (found, expected) in found.iter().zip(expected) {
                assert!(distance(*found, *expected) < 1e-6, "{found:?}");
            }
        }
    }

    #[test]
    fn test_finds_where_lines_and_circles_cross() {
        let level = Path::new(vec![[0., 2.], [10., 2.]]);
        let upright = Path::new(vec![[4., 0.], [4., 9.]]);
        assert_crossings(&level, &upright, &[[4., 2.]]);
        let short = Path::new(vec![[4., 3.], [4., 9.]]);
        assert_crossings(&level, &short, &[]);
        assert_crossings(&level, &Path::new(vec![[0., 3.], [10., 3.]]), &[]);

        let round = circle([4., 4.], 5.);
        assert_crossings(&upright, &round, &[[4., 9.]]);
        assert_crossings(&round, &circle([10., 4.], 5.), &[[7., 0.], [7., 8.]]);
        assert_crossings(&round, &circle([4., 4.], 3.), &[]);
    }

    #[test]
    fn test_puts_the_pieces_of_a_round_edge_together() {
        let at = |angle: f32| [5. * angle.cos(), 5. * angle.sin(), 1.];
        let mut corners: Vec<_> = (0..=8).map(|step| at(step as f32 * 0.2)).collect();
        corners.extend([[0., 0., 1.], at(0.)]);
        let pieces = corners.windows(2).map(|ends| Segment {
            start: ends[0],
            end: ends[1],
        });
        let edges = edges_of(&pieces.collect::<Vec<_>>());
        let sizes: Vec<_> = edges.iter().map(Vec::len).collect();
        assert_eq!(sizes, [9, 2, 2]);
        let flat = edges[0]
            .iter()
            .map(|[x, y, _]| [f64::from(*x), f64::from(*y)]);
        let (center, radius) = circle_through(&flat.collect::<Vec<_>>()).unwrap();
        assert!(distance(center, [0., 0.]) < 1e-4 && (radius - 5.).abs() < 1e-4);
    }
}
