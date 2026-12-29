//! Where solids are inside each other, and which wall a check means. The engine
//! names bodies and points, and Zee finds what to colour from what it draws.

use engineering_workbench::camera::{
    Extent, Placement, Ray, Segment, Vector, add, cross, dot, normalized, scaled, subtract,
};

use crate::part::{Part, distance_to};

/// More pairs of triangles than this would make a motion stutter.
const MOST_PAIRS: usize = 100_000;
/// How far a drawn face can be from the exact one, in millimetres.
const FLATNESS: f32 = 0.05;

type Triangle = [Vector; 3];

/// What makes a wall the one that a check found.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fault {
    /// It has another wall close behind it.
    Thin,
    /// It faces away from this direction.
    Overhang(Vector),
}

fn extent_of(triangles: &[Triangle]) -> Option<Extent> {
    Extent::around(triangles.iter().flatten().copied())
}

fn reaches(triangle: &Triangle, extent: &Extent) -> bool {
    (0..3).all(|axis| {
        let sides = triangle.map(|corner| corner[axis]);
        let lowest = sides.into_iter().fold(f32::INFINITY, f32::min);
        let highest = sides.into_iter().fold(f32::NEG_INFINITY, f32::max);
        lowest <= extent.max[axis] && highest >= extent.min[axis]
    })
}

/// The line along which two triangles cross.
fn crossing(one: &Triangle, other: &Triangle) -> Option<Segment> {
    let through = |edges: &Triangle, face: &Triangle| -> Vec<Vector> {
        let edges = [0, 1, 2].map(|corner| (edges[corner], edges[(corner + 1) % 3]));
        let points = edges.into_iter().filter_map(|(start, end)| {
            let edge = Ray {
                origin: start,
                direction: subtract(end, start),
            };
            let share = distance_to(edge, *face)?;
            (0. ..=1.).contains(&share).then(|| edge.at(share))
        });
        points.collect()
    };
    let mut points = through(one, other);
    points.extend(through(other, one));
    let start = *points.first()?;
    let distance = |point: &Vector| {
        let way = subtract(*point, start);
        dot(way, way)
    };
    let end = points
        .into_iter()
        .max_by(|left, right| distance(left).total_cmp(&distance(right)))?;
    (distance(&end) > 1e-8).then_some(Segment { start, end })
}

/// The point of a triangle that is nearest to another point.
fn nearest_on([one, two, three]: Triangle, point: Vector) -> Vector {
    let on_edge = |start: Vector, end: Vector| {
        let way = subtract(end, start);
        let length = dot(way, way).max(1e-12);
        let share = (dot(subtract(point, start), way) / length).clamp(0., 1.);
        add(start, scaled(way, share))
    };
    let normal = cross(subtract(two, one), subtract(three, one));
    let straight = Ray {
        origin: point,
        direction: normal,
    };
    if let Some(distance) = distance_to(straight, [one, two, three]) {
        return straight.at(distance);
    }
    let edges = [on_edge(one, two), on_edge(two, three), on_edge(three, one)];
    let distance = |at: &Vector| {
        let way = subtract(*at, point);
        dot(way, way)
    };
    let [first, others @ ..] = edges;
    others.into_iter().fold(first, |nearest, at| {
        if distance(&at) < distance(&nearest) {
            at
        } else {
            nearest
        }
    })
}

impl Part {
    fn triangles_in(&self, indices: std::ops::Range<usize>) -> impl Iterator<Item = Triangle> {
        let corners = self.indices.get(indices).unwrap_or_default();
        corners.as_chunks::<3>().0.iter().filter_map(|corners| {
            let [one, two, three] = corners.map(|corner| self.vertices.get(corner as usize));
            Some([one?.position, two?.position, three?.position])
        })
    }

    /// The bodies of a placed component, by the name that the engine gives it.
    pub fn body_indices_within(&self, occurrence: &str) -> Vec<usize> {
        let bodies = self.bodies.iter().enumerate();
        let within = bodies.filter(|(_, body)| {
            let mut path = String::new();
            body.within.iter().any(|name| {
                if !path.is_empty() {
                    path.push('/');
                }
                path.push_str(name);
                path == occurrence || name.as_ref() == occurrence
            })
        });
        within.map(|(index, _)| index).collect()
    }

    /// The lines where some bodies go into others. `placements` is where they
    /// are during a motion.
    pub fn overlap(&self, placements: &[Placement], sides: [&[usize]; 2]) -> Vec<Segment> {
        let [one, other] = sides.map(|bodies| -> Vec<Triangle> {
            let bodies = bodies.iter().filter_map(|index| {
                let placement = placements.get(*index).copied();
                Some((
                    self.bodies.get(*index)?,
                    placement.unwrap_or(Placement::NONE),
                ))
            });
            bodies
                .flat_map(|(body, placement)| {
                    self.triangles_in(body.indices.clone())
                        .map(move |triangle| triangle.map(|corner| placement.point(corner)))
                })
                .collect()
        });
        let (Some(around_one), Some(around_other)) = (extent_of(&one), extent_of(&other)) else {
            return Vec::new();
        };
        let near = |triangles: Vec<Triangle>, extent: Extent| -> Vec<Triangle> {
            let triangles = triangles.into_iter();
            triangles
                .filter(|triangle| reaches(triangle, &extent))
                .collect()
        };
        let (one, other) = (near(one, around_other), near(other, around_one));
        if one.len().saturating_mul(other.len()) > MOST_PAIRS {
            return Vec::new();
        }
        let pairs = one
            .iter()
            .flat_map(|left| other.iter().map(move |right| (left, right)));
        pairs
            .filter_map(|(left, right)| crossing(left, right))
            .collect()
    }

    /// The face that a check means with a point. Where faces meet, more than
    /// one has that point.
    pub fn faulty_face(&self, body: &str, point: Vector, fault: Fault) -> Option<usize> {
        let faces = self.faces.iter().enumerate();
        let touching = faces.filter_map(|(index, face)| {
            let triangles = self.triangles_in(face.indices.clone());
            let distances = triangles.map(|triangle| {
                let way = subtract(nearest_on(triangle, point), point);
                (dot(way, way).sqrt(), triangle)
            });
            let (distance, triangle) =
                distances.min_by(|left, right| left.0.total_cmp(&right.0))?;
            Some((index, distance, triangle))
        });
        let touching: Vec<_> = touching.collect();
        let is_named = |index: usize| {
            let face = self.faces.get(index);
            let body_of_face = face.and_then(|face| self.bodies.get(face.body));
            body_of_face.is_some_and(|found| found.name == *body)
        };
        let nearest = touching.iter().map(|(_, distance, _)| *distance);
        let limit = nearest.fold(f32::INFINITY, f32::min) + FLATNESS;
        let touching = touching.into_iter();
        let touching = touching.filter(|(_, distance, _)| *distance <= limit);
        touching
            .map(|(index, _, triangle)| {
                let score = self.score(index, triangle, fault);
                (index, !is_named(index), score)
            })
            .min_by(|left, right| (left.1.cmp(&right.1)).then(left.2.total_cmp(&right.2)))
            .map(|(index, ..)| index)
    }

    /// The lower, the more a face has the fault.
    fn score(&self, face: usize, [one, two, three]: Triangle, fault: Fault) -> f32 {
        let outward = normalized(cross(subtract(two, one), subtract(three, one)));
        let corner = self.faces.get(face).map(|face| face.indices.start);
        let corner = corner.and_then(|corner| self.indices.get(corner));
        let vertex = corner.and_then(|corner| self.vertices.get(*corner as usize));
        let is_reversed = vertex.is_some_and(|vertex| dot(vertex.normal, outward) < 0.);
        let outward = if is_reversed {
            scaled(outward, -1.)
        } else {
            outward
        };
        let inward = scaled(outward, -1.);
        match fault {
            Fault::Overhang(up) => dot(outward, up),
            Fault::Thin => {
                let middle = scaled(add(add(one, two), three), 1. / 3.);
                let ray = Ray {
                    origin: middle,
                    direction: inward,
                };
                let body = self.faces.get(face).map(|face| face.body);
                let body = body.and_then(|body| self.bodies.get(body));
                let walls = body.into_iter();
                let walls = walls.flat_map(|body| self.triangles_in(body.indices.clone()));
                let distances = walls.filter_map(|triangle| distance_to(ray, triangle));
                let behind = distances.filter(|distance| *distance > 1e-3);
                behind.fold(f32::INFINITY, f32::min)
            }
        }
    }

    /// Whether another part looks the same, so that what was found on one is
    /// true for the other.
    pub fn has_shape_of(&self, other: &Self) -> bool {
        self.indices == other.indices
            && self.vertices == other.vertices
            && self.bodies.len() == other.bodies.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::part::Body;

    #[test]
    fn test_finds_where_bodies_cross() {
        let mut part = crate::section::tests::cubes(&[20.]);
        let first = &part.bodies[0];
        let second = Body {
            name: "Second".into(),
            within: Vec::new(),
            color: first.color,
            indices: first.indices.clone(),
        };
        part.bodies.push(second);
        let apart = Placement {
            origin: [200., 0., 0.],
            ..Placement::NONE
        };
        assert!(
            part.overlap(&[Placement::NONE, apart], [&[0], &[1]])
                .is_empty()
        );
        let into = Placement {
            origin: [15., 3., 3.],
            ..Placement::NONE
        };
        let lines = part.overlap(&[Placement::NONE, into], [&[0], &[1]]);
        assert!(!lines.is_empty());
        let extent = part.solid_extent().unwrap();
        for end in lines.iter().flat_map(|line| [line.start, line.end]) {
            for axis in 0..3 {
                let reach = extent.min[axis] - 1e-3..=extent.max[axis] + 1e-3;
                assert!(reach.contains(&end[axis]), "{end:?} is in the first cube");
            }
        }
    }

    #[test]
    fn test_finds_the_face_at_an_edge() {
        let part = crate::section::tests::cubes(&[20.]);
        let extent = part.solid_extent().unwrap();
        // The lower edge belongs to the bottom and to a side.
        let edge = [extent.min[0], extent.middle()[1], extent.min[2]];
        let body = part.bodies[0].name.clone();
        let face = part.faulty_face(&body, edge, Fault::Overhang([0., 0., 1.]));
        let triangles = part.triangles_in(part.faces[face.unwrap()].indices.clone());
        for corner in triangles.flatten() {
            assert_eq!(corner[2], extent.min[2]);
        }
    }
}
