//! What the engine shows of the wind tunnel with three dimensions. All lengths
//! are in cells of the tunnel.

use engineering_workbench::{
    Chart,
    camera::{
        Camera, Extent, Plane, Ray, Vector, Vertex, add, cross, dot, normalized, scaled, subtract,
    },
};
use gpui::{Pixels, Point};
use serde::Deserialize;
use ui::SharedString;

use crate::tunnel::{View, from_hexadecimal};

/// A layer that is seen from its side moves too far for each point of the
/// screen, so below this share it stays where it is.
const LEAST_SLOPE: f32 = 0.15;

#[derive(Debug, Deserialize)]
pub struct Space {
    pub size: Vector,
    pub shape_id: u64,
    /// Rows of points with a skin between them. They only come when the shape
    /// is new.
    pub shape: Option<Vec<Vec<Vec<Vector>>>>,
    /// How far the shape has turned around the first axis, in radians.
    pub turned: f32,
    pub origin: Vector,
    /// The first one and the one that stands on it, if there is one.
    pub layers: Vec<Layer>,
    /// What a person calls the shape, and its middle.
    pub part: SharedString,
    pub centre: Vector,
    /// What lies at the two ends of each side of the tunnel.
    pub ways: [[SharedString; 2]; 3],
    /// How far a layer can go from the centre at once.
    pub offsets: Vec<(SharedString, f32)>,
    pub view: View,
    /// What the ends of the colors mean.
    pub ends: [SharedString; 2],
    /// Three numbers for each dot, in tenths of a cell.
    pub smoke: Vec<i32>,
    pub probe: Vector,
    pub charts: Vec<Chart>,
    pub readings: Vec<SharedString>,
    /// What a person still waits for.
    pub state: Option<SharedString>,
    pub note: SharedString,
}

#[derive(Debug, Deserialize)]
pub struct Layer {
    /// The direction in which it moves.
    pub axis: usize,
    pub corner: Vector,
    pub across: Vector,
    pub down: Vector,
    pub width: usize,
    pub height: usize,
    /// Zero is outside of the tunnel.
    #[serde(deserialize_with = "from_hexadecimal")]
    pub cells: Vec<u8>,
}

impl Space {
    pub fn extent(&self) -> Extent {
        Extent {
            min: [0.; 3],
            max: self.size.map(|side| side - 1.),
        }
    }

    pub fn dots(&self) -> impl Iterator<Item = Vector> {
        let dots = self.smoke.chunks_exact(3);
        dots.map(|dot| std::array::from_fn(|side| dot[side] as f32 / 10.))
    }

    /// The first layer that a line meets inside of the tunnel, and where.
    pub fn layer_at(&self, ray: Ray) -> Option<(usize, Vector)> {
        let places = self.layers.iter().enumerate();
        let places = places.filter_map(|(index, layer)| Some((index, layer.crossed_by(ray)?)));
        let far = |place: &Vector| dot(subtract(*place, ray.origin), ray.direction);
        places.min_by(|(_, one), (_, other)| far(one).total_cmp(&far(other)))
    }

    /// Where a point is, as shares of the sides of the tunnel.
    pub fn shares(&self, point: Vector) -> [f32; 3] {
        std::array::from_fn(|side| (point[side] / (self.size[side] - 1.).max(1.)).clamp(0., 1.))
    }

    /// Where a layer is along its axis, as a share of the tunnel.
    pub fn layer_share(&self, index: usize) -> Option<f32> {
        let layer = self.layers.get(index)?;
        self.shares(layer.middle()).get(layer.axis).copied()
    }

    /// Where a layer is when it goes from the centre of the part, as a share of
    /// the tunnel. There is no answer outside of it.
    pub fn share_from_centre(&self, index: usize, way: f32) -> Option<f32> {
        let axis = self.layers.get(index)?.axis;
        let share = (self.centre.get(axis)? + way) / (self.size.get(axis)? - 1.).max(1.);
        (0. ..=1.).contains(&share).then_some(share)
    }

    /// How far along its axis a layer follows a move of the mouse, as a share of
    /// the tunnel. There is no answer when the axis points at the person.
    pub fn layer_moved(&self, index: usize, camera: &Camera, moved: Point<Pixels>) -> Option<f32> {
        let layer = self.layers.get(index)?;
        let axis: Vector = std::array::from_fn(|side| f32::from(u8::from(side == layer.axis)));
        let slope = [dot(axis, camera.right), -dot(axis, camera.up)];
        let square = slope[0] * slope[0] + slope[1] * slope[1];
        if square < LEAST_SLOPE * LEAST_SLOPE {
            return None;
        }
        let along = moved.x.as_f32() * slope[0] + moved.y.as_f32() * slope[1];
        let side = self.size.get(layer.axis)? - 1.;
        Some(along / square / camera.scale / side.max(1.))
    }

    /// Looks at the shape as if the camera had turned instead of it.
    pub fn camera_for_shape(&self, camera: Camera) -> Camera {
        let (sine, cosine) = self.turned.sin_cos();
        let back = |[x, y, z]: Vector| [x, y * cosine - z * sine, z * cosine + y * sine];
        Camera {
            target: add(self.origin, back(subtract(camera.target, self.origin))),
            right: back(camera.right),
            up: back(camera.up),
            scale: camera.scale,
        }
    }
}

impl Layer {
    fn middle(&self) -> Vector {
        let half = |count: usize| count.saturating_sub(1) as f32 / 2.;
        let across = scaled(self.across, half(self.width));
        let down = scaled(self.down, half(self.height));
        add(self.corner, add(across, down))
    }

    fn crossed_by(&self, ray: Ray) -> Option<Vector> {
        let plane = Plane {
            origin: self.corner,
            x_dir: self.across,
            y_dir: self.down,
        };
        let place = plane.crossed_by(ray)?;
        let [column, row] = place.map(f32::round);
        let is_on_layer =
            (0. ..self.width as f32).contains(&column) && (0. ..self.height as f32).contains(&row);
        let cell = is_on_layer.then_some(row as usize * self.width + column as usize)?;
        let value = self.cells.get(cell).copied()?;
        (value > 0).then(|| plane.point_at(place))
    }
}

/// The skin of a shape, made of triangles.
#[derive(Debug, Default)]
pub struct Mesh {
    pub vertices: Vec<Vertex>,
    pub indices: Vec<u32>,
}

impl Mesh {
    pub fn new(surfaces: &[Vec<Vec<Vector>>]) -> Self {
        let mut mesh = Self::default();
        for rows in surfaces {
            mesh.add(rows);
        }
        mesh
    }

    fn add(&mut self, rows: &[Vec<Vector>]) {
        let first = self.vertices.len();
        let width = rows.first().map_or(0, Vec::len);
        // Rows of other lengths would mix up the triangles.
        if width < 2 || rows.iter().any(|row| row.len() != width) {
            return;
        }
        for (index, row) in rows.iter().enumerate() {
            let below = &rows[index.saturating_sub(1)];
            let above = &rows[(index + 1).min(rows.len() - 1)];
            for (column, position) in row.iter().enumerate() {
                let along = subtract(
                    row[(column + 1).min(width - 1)],
                    row[column.saturating_sub(1)],
                );
                let normal = cross(along, subtract(above[column], below[column]));
                self.vertices.push(Vertex {
                    position: *position,
                    normal: normalized(normal),
                });
            }
        }
        for row in 1..rows.len() {
            for column in 1..width {
                let corner = |row: usize, column: usize| (first + row * width + column) as u32;
                let [one, two, three, four] = [
                    corner(row - 1, column - 1),
                    corner(row - 1, column),
                    corner(row, column - 1),
                    corner(row, column),
                ];
                self.indices.extend([one, two, three, three, two, four]);
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use gpui::{point, px, size};
    use serde_json::json;

    use super::*;

    /// A tunnel of 11 by 9 by 5 cells, with an upright layer across its middle and
    /// one along it.
    pub fn space(view: &str) -> Space {
        let mut cells = "ff".repeat(9 * 4);
        cells.push_str(&"00".repeat(9));
        serde_json::from_value(json!({
            "size": [11, 9, 5],
            "shape_id": 1,
            // A blade that points up from the axis.
            "shape": [[[[2, 3.5, 2], [2, 4.5, 2]], [[2, 3.5, 4], [2, 4.5, 4]]]],
            "turned": 0,
            "origin": [2, 4, 2],
            "layers": [{
                "axis": 0, "corner": [5, 0, 4], "across": [0, 1, 0], "down": [0, 0, -1],
                "normal": [-1, 0, 0], "width": 9, "height": 5, "cells": cells,
            }, {
                "axis": 1, "corner": [0, 7, 4], "across": [1, 0, 0], "down": [0, 0, -1],
                "normal": [0, 1, 0], "width": 11, "height": 5, "cells": "01".repeat(11 * 5),
            }],
            "part": "Blade",
            "centre": [2, 4, 2],
            "ways": [["Upstream", "Downstream"], ["Left", "Right"], ["Down", "Up"]],
            "offsets": [["1 Chord", 2], ["4 Chord", 8]],
            "view": view,
            "ends": ["0 m/s", "20 m/s"],
            "smoke": [80, 20, 15],
            "probe": [8, 6, 3],
            "charts": [],
            "readings": [],
            "state": null,
            "note": "",
        }))
        .unwrap()
    }

    /// From the front, with the span to the right.
    pub fn from_the_front(scale: f32) -> Camera {
        Camera {
            target: [5., 4., 2.],
            right: [0., -1., 0.],
            up: [0., 0., 1.],
            scale,
        }
    }

    #[test]
    fn test_finds_the_layer_under_the_mouse() {
        let space = space("Speed");
        let canvas = size(px(200.), px(100.));
        let camera = from_the_front(10.);
        let hit = |x, y| space.layer_at(camera.ray(point(px(x), px(y)), canvas));
        let (layer, place) = hit(110., 40.).unwrap();
        assert_eq!((layer, place), (0, [5., 3., 3.]));
        assert_eq!(space.shares(place), [0.5, 0.375, 0.75]);
        // The last row is outside of the tunnel, and so is what is beside it.
        assert_eq!(hit(110., 70.), None);
        assert_eq!(hit(10., 50.), None);
        assert_eq!(space.layer_share(0), Some(0.5));
        assert_eq!(space.layer_share(1), Some(0.875));
        assert_eq!(space.layer_share(2), None);
        assert_eq!(space.share_from_centre(0, 0.), Some(0.2));
        assert_eq!(space.share_from_centre(0, 8.), Some(1.));
        assert_eq!(space.share_from_centre(1, 8.), None);
        // The layer cannot move towards the person.
        let moved = point(px(20.), px(0.));
        assert_eq!(space.layer_moved(0, &camera, moved), None);
        let beside = Camera {
            right: [1., 0., 0.],
            ..camera
        };
        assert_eq!(space.layer_moved(0, &beside, moved), Some(0.2));

        // From the side the layer along the flow comes first where both are.
        let corner = std::f32::consts::FRAC_1_SQRT_2;
        let camera = Camera {
            target: [5., 7., 2.],
            right: [corner, -corner, 0.],
            up: [0., 0., 1.],
            scale: 10.,
        };
        let hit = |x| space.layer_at(camera.ray(point(px(x), px(50.)), canvas));
        let layers = [-20., 20.].map(|far| hit(100. + far).unwrap().0);
        assert_ne!(layers[0], layers[1]);
    }

    #[test]
    fn test_a_skin_has_a_side_for_the_light() {
        let mesh = Mesh::new(&space("Speed").shape.unwrap());
        assert_eq!(mesh.vertices.len(), 4);
        assert_eq!(mesh.indices, [0, 1, 2, 2, 1, 3]);
        assert!(mesh.vertices.iter().all(|it| it.normal[0].abs() == 1.));
        let uneven = vec![vec![[0.; 3]; 2], vec![[0.; 3]; 3]];
        assert!(Mesh::new(&[uneven]).vertices.is_empty());
    }
}
