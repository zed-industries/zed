//! The smooth shape that a cage of flat faces stands for. The engine makes it
//! only when a person has finished, so Zee works it out while they pull at the
//! cage. This is the method of Catmull and Clark, with sharp edges after DeRose.

use std::collections::HashMap;

use engineering_workbench::camera::{
    Vector, Vertex, add, cross, dot, normalized, scaled, subtract,
};

/// More faces than this take too long for each frame of a drag.
const MOST_FACES: usize = 30_000;
const MOST_LEVELS: usize = 3;
/// How far two faces can lean from each other and still look like one, as the
/// cosine of the angle.
const SMOOTH: f32 = 0.8;

pub type Ends = [usize; 2];

pub fn ends(one: usize, other: usize) -> Ends {
    [one.min(other), one.max(other)]
}

pub fn edges_of(face: &[usize]) -> impl Iterator<Item = Ends> + '_ {
    let next = face.iter().cycle().skip(1);
    face.iter().zip(next).map(|(one, other)| ends(*one, *other))
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Shape {
    pub points: Vec<Vector>,
    pub faces: Vec<Vec<usize>>,
    /// For how many rounds an edge or a point stays sharp.
    pub sharp_edges: HashMap<Ends, f32>,
    pub sharp_points: HashMap<usize, f32>,
}

struct Edge {
    ends: Ends,
    faces: Vec<usize>,
    sharpness: f32,
}

fn middle(points: impl IntoIterator<Item = Vector>) -> Vector {
    let (sum, count) = points
        .into_iter()
        .fold(([0.; 3], 0.), |(sum, count), point| {
            (add(sum, point), count + 1.)
        });
    scaled(sum, 1. / f32::max(count, 1.))
}

fn between(from: Vector, to: Vector, share: f32) -> Vector {
    add(from, scaled(subtract(to, from), share.clamp(0., 1.)))
}

impl Shape {
    fn point(&self, index: usize) -> Vector {
        self.points.get(index).copied().unwrap_or_default()
    }

    /// Edges in a fixed order, with the faces on both sides.
    fn edges(&self) -> Vec<Edge> {
        let mut places: HashMap<Ends, usize> = HashMap::new();
        let mut edges: Vec<Edge> = Vec::new();
        for (index, face) in self.faces.iter().enumerate() {
            for ends in edges_of(face) {
                let place = *places.entry(ends).or_insert(edges.len());
                match edges.get_mut(place) {
                    Some(edge) => edge.faces.push(index),
                    None => edges.push(Edge {
                        ends,
                        faces: vec![index],
                        sharpness: self.sharp_edges.get(&ends).copied().unwrap_or_default(),
                    }),
                }
            }
        }
        for edge in &mut edges {
            if edge.faces.len() != 2 {
                edge.sharpness = f32::INFINITY;
            }
        }
        edges
    }

    /// The edges with a face on one side only.
    pub fn open_edges(&self) -> Vec<Ends> {
        let edges = self.edges().into_iter();
        let open = edges.filter(|edge| edge.faces.len() == 1);
        open.map(|edge| edge.ends).collect()
    }

    fn refined(&self) -> Self {
        let edges = self.edges();
        let centers: Vec<Vector> = self
            .faces
            .iter()
            .map(|face| middle(face.iter().map(|corner| self.point(*corner))))
            .collect();
        let center = |face: &usize| centers.get(*face).copied().unwrap_or_default();

        let mut edges_at: Vec<Vec<&Edge>> = Vec::new();
        edges_at.resize_with(self.points.len(), Vec::new);
        for edge in &edges {
            for end in edge.ends {
                if let Some(edges) = edges_at.get_mut(end) {
                    edges.push(edge);
                }
            }
        }
        let mut faces_at = vec![Vec::new(); self.points.len()];
        for (index, face) in self.faces.iter().enumerate() {
            for corner in face {
                if let Some(faces) = faces_at.get_mut(*corner) {
                    faces.push(index);
                }
            }
        }

        let halfway = |edge: &Edge| middle(edge.ends.map(|end| self.point(end)));
        let mut points: Vec<Vector> = Vec::with_capacity(self.points.len() + edges.len());
        for (index, (edges, faces)) in edges_at.iter().zip(&faces_at).enumerate() {
            let point = self.point(index);
            let count = edges.len() as f32;
            if edges.is_empty() {
                points.push(point);
                continue;
            }
            let around = middle(faces.iter().map(center));
            let across = middle(edges.iter().map(|edge| halfway(edge)));
            let sum = add(add(around, scaled(across, 2.)), scaled(point, count - 3.));
            let smooth = scaled(sum, 1. / count);
            let sharp: Vec<_> = edges.iter().filter(|edge| edge.sharpness > 0.).collect();
            let sharpness =
                sharp.iter().map(|edge| edge.sharpness).sum::<f32>() / sharp.len().max(1) as f32;
            let moved = match sharp.as_slice() {
                [] | [_] => smooth,
                [one, other] => {
                    let along = middle([halfway(one), halfway(other)]);
                    between(smooth, middle([point, along]), sharpness)
                }
                _ => between(smooth, point, sharpness),
            };
            let held = self.sharp_points.get(&index).copied().unwrap_or_default();
            points.push(between(moved, point, held));
        }
        for edge in &edges {
            let sharp = halfway(edge);
            points.push(match edge.faces.as_slice() {
                [one, other] => {
                    let smooth = middle([sharp, middle([center(one), center(other)])]);
                    between(smooth, sharp, edge.sharpness)
                }
                _ => sharp,
            });
        }
        let (first_edge, first_face) = (self.points.len(), points.len());
        points.extend(&centers);

        let places: HashMap<Ends, usize> = edges
            .iter()
            .enumerate()
            .map(|(index, edge)| (edge.ends, first_edge + index))
            .collect();
        let mut faces = Vec::with_capacity(self.faces.len() * 4);
        for (index, face) in self.faces.iter().enumerate() {
            let halves: Vec<_> = edges_of(face)
                .filter_map(|ends| places.get(&ends).copied())
                .collect();
            let before = halves.iter().cycle().skip(halves.len().saturating_sub(1));
            for ((corner, after), before) in face.iter().zip(&halves).zip(before) {
                faces.push(vec![*corner, *after, first_face + index, *before]);
            }
        }
        let mut sharp_edges = HashMap::new();
        for edge in edges.iter().filter(|edge| edge.faces.len() == 2) {
            if edge.sharpness > 1.
                && let Some(half) = places.get(&edge.ends)
            {
                for end in edge.ends {
                    sharp_edges.insert(ends(end, *half), edge.sharpness - 1.);
                }
            }
        }
        let held = self.sharp_points.iter();
        let held = held.filter(|(_, sharpness)| **sharpness > 1.);
        Self {
            points,
            faces,
            sharp_edges,
            sharp_points: held
                .map(|(point, sharpness)| (*point, sharpness - 1.))
                .collect(),
        }
    }

    /// The smooth shape, in small flat faces.
    pub fn smooth(&self) -> Self {
        let mut shape = self.clone();
        for _ in 0..MOST_LEVELS {
            if shape.faces.len() * 4 > MOST_FACES {
                break;
            }
            shape = shape.refined();
        }
        shape
    }

    /// Triangles with a shading that keeps sharp edges sharp.
    pub fn triangles(&self) -> (Vec<Vertex>, Vec<u32>) {
        let normals: Vec<Vector> = self
            .faces
            .iter()
            .map(|face| {
                let center = middle(face.iter().map(|corner| self.point(*corner)));
                let next = face.iter().cycle().skip(1);
                face.iter().zip(next).fold([0.; 3], |sum, (corner, next)| {
                    let sides = [corner, next].map(|index| subtract(self.point(*index), center));
                    add(sum, cross(sides[0], sides[1]))
                })
            })
            .collect();
        let mut normals_at = vec![Vec::new(); self.points.len()];
        for (face, normal) in self.faces.iter().zip(&normals) {
            for corner in face {
                if let Some(normals) = normals_at.get_mut(*corner) {
                    normals.push(*normal);
                }
            }
        }
        let (mut vertices, mut indices) = (Vec::new(), Vec::new());
        for (face, normal) in self.faces.iter().zip(&normals) {
            let first = vertices.len() as u32;
            let flat = normalized(*normal);
            for corner in face {
                let around = normals_at.get(*corner).into_iter().flatten();
                let near = around.filter(|other| dot(normalized(**other), flat) > SMOOTH);
                let sum = near.fold([0.; 3], |sum, other| add(sum, *other));
                vertices.push(Vertex {
                    position: self.point(*corner),
                    normal: normalized(sum),
                });
            }
            for last in 2..face.len() as u32 {
                indices.extend([first, first + last - 1, first + last]);
            }
        }
        (vertices, indices)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cube() -> Shape {
        let corner =
            |index: usize| [0, 1, 2].map(|axis| if index >> axis & 1 == 0 { -10. } else { 10. });
        let faces = [
            [0, 2, 3, 1],
            [4, 5, 7, 6],
            [0, 1, 5, 4],
            [2, 6, 7, 3],
            [0, 4, 6, 2],
            [1, 3, 7, 5],
        ];
        Shape {
            points: (0..8).map(corner).collect(),
            faces: faces.map(|face| face.to_vec()).to_vec(),
            ..Shape::default()
        }
    }

    fn reach(shape: &Shape) -> f32 {
        let sides = shape.points.iter().map(|point| point[2]);
        sides.fold(f32::MIN, f32::max)
    }

    #[test]
    fn test_a_cube_becomes_round_unless_it_is_sharp() {
        let smooth = cube().smooth();
        assert_eq!(smooth.faces.len(), 6 * 64);
        assert!(smooth.open_edges().is_empty());
        assert!((8. ..9.).contains(&reach(&smooth)), "{}", reach(&smooth));

        let mut sharp = cube();
        let edges: Vec<_> = sharp.faces.iter().flat_map(|face| edges_of(face)).collect();
        sharp.sharp_edges = edges.into_iter().map(|ends| (ends, 10.)).collect();
        let smooth = sharp.smooth();
        assert!((reach(&smooth) - 10.).abs() < 1e-4);
        let (vertices, indices) = smooth.triangles();
        assert_eq!(indices.len(), 6 * 64 * 6);
        let is_square = |vertex: &Vertex| vertex.normal.iter().any(|side| side.abs() > 0.999);
        assert!(vertices.iter().all(is_square));
    }

    #[test]
    fn test_an_open_sheet_keeps_its_height_and_rounds_its_corners() {
        let mut sheet = cube();
        sheet.faces.truncate(1);
        assert_eq!(sheet.open_edges().len(), 4);
        let smooth = sheet.smooth();
        let of_sheet = smooth.faces.iter().flatten();
        let far = of_sheet.map(|corner| {
            let [x, y, z] = smooth.points[*corner];
            assert!((z + 10.).abs() < 1e-4);
            x.hypot(y)
        });
        assert!(far.fold(0., f32::max) < 10.);
    }
}
